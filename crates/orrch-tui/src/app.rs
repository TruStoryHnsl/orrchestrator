use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use orrch_core::process_manager::SessionEvent;
use orrch_core::usage::{self, UsageEvent, UsageRecord};
use orrch_core::{
    BackendKind, CONTINUE_DEV_PROMPT, ColorTag, FeedbackItem, FeedbackStatus, OutputSignal,
    ProcessManager, Project, SessionState, Temperature, agents_dir, analyze_output, infer_state,
    load_agents, load_projects,
};
use orrch_retrospect::{ErrorStore, SolutionTracker};
use tokio::sync::mpsc;

use crate::editor::{PendingEditor, VimKind, VimRequest};

/// Translate a crossterm key event into a tmux `send-keys` argument.
///
/// Returns `None` for keys that have no useful tmux representation (e.g.
/// pure modifier presses). Modifiers map to tmux's `C-`, `M-`, `S-`
/// prefixes — `S-` is omitted for letter keys because the uppercase form
/// already carries the shift meaning.
#[allow(dead_code)] // retained for future raw-key forwarding paths; covered by unit tests below.
fn key_to_tmux_spec(code: KeyCode, mods: KeyModifiers) -> Option<String> {
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let alt = mods.contains(KeyModifiers::ALT);
    let shift = mods.contains(KeyModifiers::SHIFT);

    let base: String = match code {
        KeyCode::Char(c) => {
            // For Ctrl combos tmux uses C-<lowercase letter>; for plain
            // chars, send the literal (uppercase preserved for shifted
            // letter keys courtesy of crossterm).
            if ctrl {
                let lower = c.to_ascii_lowercase();
                return Some(format_key_spec(&format!("{lower}"), true, alt, false));
            }
            // Bare printable char — let tmux handle it via `-l` literal mode
            // by returning a marker the caller recognizes. We use a special
            // prefix `LITERAL:` so the helper knows to invoke `send-keys -l`.
            return Some(format!("LITERAL:{c}"));
        }
        KeyCode::Enter => "Enter".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => "BTab".into(),
        KeyCode::Backspace => "BSpace".into(),
        KeyCode::Delete => "DC".into(),
        KeyCode::Insert => "IC".into(),
        KeyCode::Esc => "Escape".into(),
        KeyCode::Up => "Up".into(),
        KeyCode::Down => "Down".into(),
        KeyCode::Left => "Left".into(),
        KeyCode::Right => "Right".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PPage".into(),
        KeyCode::PageDown => "NPage".into(),
        KeyCode::F(n) if (1..=12).contains(&n) => format!("F{n}"),
        _ => return None,
    };

    Some(format_key_spec(&base, ctrl, alt, shift))
}

#[allow(dead_code)] // helper for `key_to_tmux_spec`; kept paired with it.
fn format_key_spec(base: &str, ctrl: bool, alt: bool, shift: bool) -> String {
    let mut prefix = String::new();
    if ctrl {
        prefix.push_str("C-");
    }
    if alt {
        prefix.push_str("M-");
    }
    if shift {
        prefix.push_str("S-");
    }
    format!("{prefix}{base}")
}

// ─── Scroll Infrastructure (INS-005) ─────────────────────────────────

/// Reusable scroll state for any list panel.
///
/// Tracks selected index, viewport height, and scroll offset with
/// auto-clamping. Provides standard keybind methods (up/down/page/home/end)
/// and a scroll indicator helper.
#[derive(Debug, Clone, Default)]
pub struct ScrollState {
    /// Currently selected item index.
    pub selected: usize,
    /// Scroll offset (first visible item index).
    pub offset: usize,
    /// Number of visible rows in the viewport (set by the renderer).
    pub viewport: usize,
    /// Total number of items in the list.
    pub total: usize,
}

impl ScrollState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update total item count and clamp selected/offset.
    pub fn set_total(&mut self, total: usize) {
        self.total = total;
        if total == 0 {
            self.selected = 0;
            self.offset = 0;
        } else {
            self.selected = self.selected.min(total - 1);
            self.clamp_offset();
        }
    }

    /// Move selection up by one. Returns true if selection changed.
    pub fn up(&mut self) -> bool {
        if self.selected > 0 {
            self.selected -= 1;
            self.clamp_offset();
            true
        } else {
            false
        }
    }

    /// Move selection down by one.
    pub fn down(&mut self) -> bool {
        if self.total > 0 && self.selected < self.total - 1 {
            self.selected += 1;
            self.clamp_offset();
            true
        } else {
            false
        }
    }

    /// Page up (move selection by viewport height).
    pub fn page_up(&mut self) {
        self.selected = self.selected.saturating_sub(self.viewport.max(1));
        self.clamp_offset();
    }

    /// Page down.
    pub fn page_down(&mut self) {
        if self.total > 0 {
            self.selected = (self.selected + self.viewport.max(1)).min(self.total - 1);
            self.clamp_offset();
        }
    }

    /// Jump to first item.
    pub fn home(&mut self) {
        self.selected = 0;
        self.offset = 0;
    }

    /// Jump to last item.
    pub fn end(&mut self) {
        if self.total > 0 {
            self.selected = self.total - 1;
            self.clamp_offset();
        }
    }

    /// Ensure offset keeps selected in view.
    fn clamp_offset(&mut self) {
        if self.viewport == 0 {
            return;
        }
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if self.selected >= self.offset + self.viewport {
            self.offset = self.selected - self.viewport + 1;
        }
    }

    /// Returns (show_up_arrow, show_down_arrow) for scroll indicators.
    pub fn indicators(&self) -> (bool, bool) {
        let up = self.offset > 0;
        let down = self.total > 0 && self.offset + self.viewport < self.total;
        (up, down)
    }
}

// ─── Panel System ─────────────────────────────────────────────────────

/// Top-level panels navigable with left/right arrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Design,    // 0 — intentions + workforce editor + library browser
    Oversee,   // 1 — project tracker
    Hypervise, // 2 — interactive multi-session management
    Analyze,   // 3 — token efficiency calibration (placeholder)
    Publish,   // 4 — release packaging + marketing (placeholder)
}

impl Panel {
    pub const ALL: [Panel; 5] = [
        Panel::Design,
        Panel::Oversee,
        Panel::Hypervise,
        Panel::Analyze,
        Panel::Publish,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Design => "Design",
            Self::Oversee => "Oversee",
            Self::Hypervise => "Hypervise",
            Self::Analyze => "Analyze",
            Self::Publish => "Publish",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Design => "Des",
            Self::Oversee => "Ove",
            Self::Hypervise => "Hyp",
            Self::Analyze => "Ana",
            Self::Publish => "Pub",
        }
    }

    pub fn tiny_label(&self) -> &'static str {
        match self {
            Self::Design => "D",
            Self::Oversee => "O",
            Self::Hypervise => "H",
            Self::Analyze => "A",
            Self::Publish => "P",
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Self::Design => 0,
            Self::Oversee => 1,
            Self::Hypervise => 2,
            Self::Analyze => 3,
            Self::Publish => 4,
        }
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Sub-views within the current panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubView {
    /// Default panel list view.
    List,
    /// Project detail (project index).
    ProjectDetail(usize),
    /// Session focus — managed session (global index into pm.sessions).
    SessionFocus(usize),
    /// External session viewer — shows conversation log (PID).
    ExternalSessionView(u32),
    /// Spawn wizard steps.
    SpawnGoal,
    SpawnWorkforce,
    SpawnAgent,
    SpawnBackend,
    /// ENG-006: engine (LLM endpoint) picker, between Backend and Host.
    SpawnEngine,
    SpawnHost,
    /// Confirm feedback delete.
    ConfirmDeleteFeedback(usize),
    /// Routing summary after feedback save.
    RoutingSummary,
    /// Confirm deprecation.
    ConfirmDeprecate(usize),
    /// Confirm marking project as complete (v1 packaging).
    ConfirmComplete(usize),
    /// Deprecated browser (opened from Facilities).
    DeprecatedBrowser,
    /// Context action menu for selected item.
    ActionMenu,
    /// Confirm permanent deletion of a deprecated project.
    ConfirmDeleteDeprecated,
    /// Global app menu (Esc from anywhere).
    AppMenu,
    /// Commit review overlay — shows instruction packages by project, allows correction loop.
    CommitReview(usize), // feedback_items index
    /// Waiting for Claude to finish a correction.
    CommitCorrecting(usize),
    /// New project wizard steps.
    NewProjectName,
    NewProjectScope,
    NewProjectConfirm,
    /// Connection manager wizard steps.
    ConnectionPreset,
    ConnectionName,
    ConnectionBaseUrl,
    ConnectionApiKey,
    ConnectionModel,
    ConnectionRateLimit,
    ConnectionConfirm,
    ConfirmDeleteConnection,
    /// Feedback submission confirmation — shows routing targets, lets user edit.
    FeedbackConfirm(usize), // index into feedback_items
    /// Workflow picker — select a workflow script to run.
    WorkflowPicker,
    /// Add Feature popup in dev map (project index).
    AddFeature(usize),
    /// Add MCP Server registration form.
    AddMcpServer,
    /// Inline rename for a workforce file (94a). Carries the item index.
    RenameWorkforce(usize),
    /// Inline rename for an idea/intentions file (94b). Carries the item index.
    RenameIdea(usize),
    /// Confirm rollback of the selected release tag (108).
    ConfirmRollback,
    /// Confirm kill of a managed session (90d). Carries the session name.
    ConfirmKillSession(String),
    /// Inline rename for a project in Oversee list (94c). Carries the project index.
    RenameProject(usize),
    /// Inline rename for a plan feature (94d).
    RenamePlanFeature {
        phase_idx: usize,
        feat_idx: usize,
    },
    /// Inline rename for a file in the Oversee file tree (OPT-014).
    /// Carries (project index, tree_nodes index).
    RenameFile {
        proj_idx: usize,
        tree_idx: usize,
    },
    /// Text input to steer a session (send keys). Carries flat session index.
    SteerSession(usize),
    /// OPT-005: text input for setting a project logo path. Carries project index.
    SetLogoPath(usize),
    /// Hypervise expanded view — fills the panel with a single session's
    /// live tmux pane and forwards every keypress to the session via
    /// `tmux send-keys`. Carries the flat session index.
    ExpandedSession(String),
    /// VIS-001: per-scope project visibility toggle popup. Esc closes,
    /// ↑/↓ navigates, Enter/Space toggles the highlighted scope.
    ScopeVisibility,
}

impl SubView {
    /// True for overlay popups/modals (drawn on top of a base panel), false for
    /// full-panel views. Used to drive generic popup scroll-offset reset and
    /// PgUp/PgDn handling. The full-panel views manage their own scrolling.
    pub fn is_popup(&self) -> bool {
        !matches!(
            self,
            SubView::List
                | SubView::ProjectDetail(_)
                | SubView::SessionFocus(_)
                | SubView::ExternalSessionView(_)
                | SubView::DeprecatedBrowser
                | SubView::ExpandedSession(_)
        )
    }
}

/// Sub-panels within the Design panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesignSub {
    Intentions, // feedback intake + ideas (was ProjectDesign)
    Workforce,  // full-stack .md editor for workflows, teams, agents, skills, tools, etc.
    Library,    // read-only browser (right-justified in tab bar)
    Plans,      // interactive PLAN.md browser across all projects
}

impl DesignSub {
    pub const ALL: [DesignSub; 4] = [
        DesignSub::Intentions,
        DesignSub::Workforce,
        DesignSub::Library,
        DesignSub::Plans,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Intentions => "Intentions",
            Self::Workforce => "Workforce",
            Self::Library => "Library",
            Self::Plans => "Plans",
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Self::Intentions => 0,
            Self::Workforce => 1,
            Self::Library => 2,
            Self::Plans => 3,
        }
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Tabs within the Workforce editor (Design > Workforce).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkforceTab {
    Harnesses, // harness definitions (read-only editor stub)
    Workflows, // workforce templates (pipelines)
    Teams,     // operation modules (alias)
    Agents,
    Skills,
    Tools,
    McpServers,
    Profiles,     // system-prompt profiles
    TrainingData, // model training data (coming soon)
    Models,       // model definitions (coming soon)
}

impl WorkforceTab {
    pub const ALL: [WorkforceTab; 10] = [
        WorkforceTab::Harnesses,
        WorkforceTab::Workflows,
        WorkforceTab::Teams,
        WorkforceTab::Agents,
        WorkforceTab::Skills,
        WorkforceTab::Tools,
        WorkforceTab::McpServers,
        WorkforceTab::Profiles,
        WorkforceTab::TrainingData,
        WorkforceTab::Models,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Harnesses => "Harnesses",
            Self::Workflows => "Workflows",
            Self::Teams => "Teams",
            Self::Agents => "Agents",
            Self::Skills => "Skills",
            Self::Tools => "Tools",
            Self::McpServers => "MCP",
            Self::Profiles => "Profiles",
            Self::TrainingData => "Training",
            Self::Models => "Models",
        }
    }

    pub fn index(&self) -> usize {
        Self::ALL.iter().position(|t| *t == *self).unwrap_or(0)
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Tabs within the Library browser (Design > Library). Read-only view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySub {
    Fit,
    Agents,
    Models,
    Harnesses,
    McpServers,
    Skills,
    Tools,
    Connections,
    PiExtensions,
}

impl LibrarySub {
    pub const ALL: [LibrarySub; 9] = [
        LibrarySub::Fit,
        LibrarySub::Agents,
        LibrarySub::Models,
        LibrarySub::Harnesses,
        LibrarySub::McpServers,
        LibrarySub::Skills,
        LibrarySub::Tools,
        LibrarySub::Connections,
        LibrarySub::PiExtensions,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::Agents => "Agents",
            Self::Models => "Models",
            Self::Harnesses => "Harnesses",
            Self::McpServers => "MCP",
            Self::Skills => "Skills",
            Self::Tools => "Tools",
            Self::Connections => "Connections",
            Self::PiExtensions => "PI Ext",
        }
    }

    pub fn index(&self) -> usize {
        Self::ALL.iter().position(|t| *t == *self).unwrap_or(0)
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Focus within the project detail view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailFocus {
    /// Section-level cursor: Up/Down cycle between Roadmap/Sessions/Files headers.
    /// Right or Enter drills into the highlighted section.
    SectionSelect,
    Roadmap,
    Sessions,
    Browser,
}

/// Which section header is highlighted in SectionSelect mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionCursor {
    Roadmap,
    Sessions,
    Browser,
}

/// Sub-tabs for the Publish panel (item 98 + overhaul point 11).
/// Publish is the marketing & distribution face of a shipped project.
/// `Brands` (NEW) holds brand profile .md files used as style guides.
/// `Compliance` is being progressively migrated to Analyze (overhaul
/// point 12); for now it remains here for back-compat — the Analyze
/// panel re-renders the same data sources alongside its own Licensing
/// and Legal sub-tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishTab {
    Packaging,
    Distribution,
    Brands,
    Compliance,
    Marketing,
    History,
}

impl PublishTab {
    pub const ALL: [PublishTab; 6] = [
        PublishTab::Packaging,
        PublishTab::Distribution,
        PublishTab::Brands,
        PublishTab::Compliance,
        PublishTab::Marketing,
        PublishTab::History,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Packaging => "Packaging",
            Self::Distribution => "Distribution",
            Self::Brands => "Brands",
            Self::Compliance => "Compliance",
            Self::Marketing => "Marketing",
            Self::History => "History",
        }
    }

    pub fn index(&self) -> usize {
        Self::ALL.iter().position(|t| *t == *self).unwrap_or(0)
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Sub-tabs for the Hypervise panel (overhaul points 8 + 10).
/// Sessions is the original list view; Loops is for autonomous workflow loops
/// orrchestrator manages programmatically; TokenUsage tracks cumulative
/// session/token usage for orrchestrator-managed sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HyperviseSub {
    Sessions,
    Loops,
    Voice,
    TokenUsage,
}

impl HyperviseSub {
    pub const ALL: [HyperviseSub; 4] = [
        HyperviseSub::Sessions,
        HyperviseSub::Loops,
        HyperviseSub::Voice,
        HyperviseSub::TokenUsage,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Loops => "Loops",
            Self::Voice => "Voice",
            Self::TokenUsage => "Token Usage",
        }
    }

    pub fn index(&self) -> usize {
        Self::ALL.iter().position(|t| *t == *self).unwrap_or(0)
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Sub-tabs for the Analyze panel (overhaul point 12).
/// Analyze is for assessing projects for market-ready status:
/// CodeReview, Licensing, Legal, Monetization, Patents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalyzeTab {
    CodeReview,
    Licensing,
    Legal,
    Monetization,
    Patents,
}

impl AnalyzeTab {
    pub const ALL: [AnalyzeTab; 5] = [
        AnalyzeTab::CodeReview,
        AnalyzeTab::Licensing,
        AnalyzeTab::Legal,
        AnalyzeTab::Monetization,
        AnalyzeTab::Patents,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::CodeReview => "Code Review",
            Self::Licensing => "Licensing",
            Self::Legal => "Legal",
            Self::Monetization => "Monetization",
            Self::Patents => "Patents",
        }
    }

    pub fn index(&self) -> usize {
        Self::ALL.iter().position(|t| *t == *self).unwrap_or(0)
    }

    pub fn next(&self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(&self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Focus pane within the intake review overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeReviewFocus {
    Raw,
    Optimized,
}

/// What a project list row maps to.
#[derive(Debug, Clone)]
pub enum ListEntry {
    SectionHeader,
    Project(usize),
    ProductionVersion(usize), // index into production_versions
    DeprecatedFolder,
    Facility(usize),
    SubProject(usize, usize),
}

// ─── Commit Review ──────────────────────────────────────────────────

/// An instruction package that Claude wrote to a project's instructions_inbox.md.
#[derive(Debug, Clone)]
pub struct CommitPackage {
    pub project_name: String,
    pub project_dir: PathBuf,
    pub entry_preview: String, // first ~5 lines of the entry
    pub entry_full: String,    // full entry text
}

// ─── Inline Tree ─────────────────────────────────────────────────────

/// A node in the inline project directory tree.
#[derive(Debug, Clone)]
pub struct TreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub depth: usize,
    pub expanded: bool,
    pub icon: &'static str,
    pub is_editable: bool,
}

// ─── Action Menu ─────────────────────────────────────────────────────

/// A context-sensitive action that can be performed on the selected item.
#[derive(Debug, Clone)]
pub struct ActionItem {
    pub key: char,     // accelerator key
    pub label: String, // display text
    pub action: ActionKind,
}

#[derive(Debug, Clone)]
pub enum ActionKind {
    SpawnSession,
    SpawnAll,  // N — multi-spawn
    StartLoop, // L — register an autonomous loop schedule for this project
    NewProject,
    WriteFeedback,
    WriteProjectFeedback(usize),
    MasterPlanAppend(usize),
    CycleTag,
    CycleScope,
    CycleTemp,      // hot/cold/ignored
    CycleLifecycle, // OPT-013: active → maintenance → archived → deprecated
    IgnoreProject,
    DeprecateProject,
    CompleteProject,
    ReloadProjects,
    GitCommit,             // commit+push selected project via Claude
    GitCommitAll,          // commit+push all dirty projects via Claude
    CycleDefaultEngine,    // ENG-006: cycle the global default engine (Config.default_engine)
    IntegrateInbox(usize), // integrate instructions_inbox.md into PLAN.md
    KillSession(String),
    SubmitFeedback(String), // filename
    ResumeFeedback(String),
    DeleteFeedback(usize),
}

// ─── App State ────────────────────────────────────────────────────────

pub struct App {
    pub pm: ProcessManager,
    pub panel: Panel,
    pub sub: SubView,
    pub focus_depth: usize, // 0=panel bar, 1=sub bar, 2=sub-sub bar, deeper=content
    pub should_quit: bool,
    pub projects_dir: PathBuf,
    pub event_rx: mpsc::UnboundedReceiver<SessionEvent>,

    // Project data — all projects, plus indices into hot/cold/facilities
    pub projects: Vec<Project>,
    pub hot_indices: Vec<usize>,
    pub cold_indices: Vec<usize>,
    pub ignored_indices: Vec<usize>,
    pub facilities: Vec<Project>, // hyperfolders (admin, etc.)
    pub project_selected: usize,  // global selection index into the rendered list
    pub session_selected: usize,
    pub roadmap_selected: usize,
    pub roadmap_scroll: usize,
    pub expanded_projects: HashSet<usize>,
    pub show_deprecated: bool, // toggled in facilities section

    /// VIS-001: scopes hidden from Oversee list. Mirrors `Config::hidden_scopes`
    /// and is persisted via `Config::save()` whenever it changes.
    pub hidden_scopes: HashSet<orrch_core::Scope>,
    /// VIS-001: cursor index inside the visibility-toggle popup
    /// (`SubView::ScopeVisibility`). 0..Scope::ALL.len().
    pub scope_visibility_selected: usize,

    // Inline directory tree in expanded project rows
    /// Project index → set of expanded directory paths (relative to project root).
    pub tree_expanded: HashMap<usize, HashSet<PathBuf>>,
    /// Project index → cached directory listing for the project root.
    pub tree_cache: HashMap<usize, Vec<TreeNode>>,
    /// Index into the flat tree listing for the selected project (if browsing tree).
    pub tree_selected: usize,
    /// True when the user is navigating inside an expanded project's tree.
    pub tree_browsing: bool,
    /// Which project index the tree browser is active in.
    pub tree_project: Option<usize>,
    /// Preview content for the currently selected tree file.
    pub tree_preview: String,

    // Design panel sub-navigation
    pub design_sub: DesignSub,

    // Spawn wizard
    pub spawn_project_idx: usize,
    pub spawn_goal_text: String,
    pub spawn_goal_from_roadmap: Option<usize>,
    pub spawn_agent_idx: usize, // 0 = no agent, 1+ = index into agent_profiles
    /// ENG-007: task importance driving the agent-layer engine choice
    /// (standard vs optimal). Default `Routine`; a future spawn-picker control
    /// lets the user bump to Important/Critical.
    pub spawn_importance: orrch_core::Importance,
    pub spawn_backend: BackendKind,
    /// ENG-006: engine picker index. 0 = "(default — resolver)", 1+ = index into
    /// the valve-filtered engine list (see `selectable_engines`).
    pub spawn_engine_idx: usize,
    pub spawn_host_idx: usize,      // 0 = local, 1+ = remote_hosts index
    pub spawn_workforce_idx: usize, // 0 = no workforce (solo), 1+ = index into loaded_workforces
    pub loaded_workforces: Vec<orrch_workforce::Workforce>,

    // Agent profiles
    pub agent_profiles: Vec<orrch_core::AgentProfile>,

    // Design > Workforce editor
    pub workforce_tab: WorkforceTab,
    pub wf_selected: usize,
    pub wf_preview_scroll: usize,

    // Design > Library browser (read-only)
    pub library_sub: LibrarySub,
    pub library_selected: usize,
    pub library_scroll: usize,
    pub library_preview_scroll: usize,

    // Shared data (used by both Workforce editor and Library browser)
    pub library_models: Vec<orrch_library::ModelEntry>,
    pub library_harnesses: Vec<orrch_library::HarnessEntry>,
    pub library_mcp_servers: Vec<orrch_library::McpServerEntry>,
    pub library_skills: Vec<(String, PathBuf)>, // (name, path) from library/skills/
    pub library_tools: Vec<(String, PathBuf)>,  // (name, path) from library/tools/
    pub library_profiles: Vec<(String, PathBuf)>, // system-prompt profiles
    pub library_pi_extensions: Vec<orrch_library::LibraryItem>, // PI extensions (.ts)
    pub connection_store: orrch_core::ConnectionStore,
    pub connection_test_status: HashMap<String, String>,
    pub connection_test_tx: std_mpsc::Sender<(String, String)>,
    pub connection_test_rx: std_mpsc::Receiver<(String, String)>,

    // HWF-005 Fit panel state
    pub fit_registry: orrch_hwfit::MachineRegistry,
    pub fit_machine_idx: usize, // index into fit_registry.all()
    pub fit_results: Vec<orrch_hwfit::FitResult>, // cached ranked rows for selected machine
    pub fit_system: Option<orrch_hwfit::SystemInfo>, // cached probe result (for header / error)
    pub fit_row: usize,         // selected row in the fit table
    pub fit_probed_machine: Option<String>, // name of machine fit_results was computed for (lazy-probe guard)

    pub valve_store: orrch_library::ValveStore,
    pub usage_tracker: orrch_core::UsageTracker,

    // Workforce Design
    pub workforce_files: Vec<(String, std::path::PathBuf)>, // (name, path)
    pub workforce_selected: usize,
    pub operation_files: Vec<(String, std::path::PathBuf)>, // (name, path)
    pub operation_selected: usize,

    // File browser (two-column: parent dir + child dir/preview)
    pub browser_parent_entries: Vec<orrch_core::DirEntry>,
    pub browser_parent_selected: usize,
    pub browser_child_entries: Vec<orrch_core::DirEntry>,
    pub browser_child_selected: usize,
    pub browser_in_child: bool,
    pub browser_path: PathBuf,
    pub browser_root: PathBuf,
    pub browser_preview: String,

    // Detail view focus: section-select / roadmap / sessions / browser
    pub detail_focus: DetailFocus,
    /// Which section is highlighted when detail_focus == SectionSelect
    pub section_cursor: SectionCursor,

    // Dev map (parsed Plan.md feature tree)
    pub devmap_phase_idx: usize, // which phase is expanded (or usize::MAX for none)
    pub devmap_selected: usize,  // flat selection index across all visible items

    // Deprecated panel (two-column browser)
    pub dep_parent_entries: Vec<orrch_core::DirEntry>,
    pub dep_parent_selected: usize,
    pub dep_child_entries: Vec<orrch_core::DirEntry>,
    pub dep_child_selected: usize,
    pub dep_in_child: bool,
    pub dep_path: PathBuf,
    pub dep_root: PathBuf,
    pub dep_preview: String,

    // Design > Plans panel (INS-001)
    /// Projects that have PLAN.md files (indices into self.projects).
    pub plans_project_indices: Vec<usize>,
    /// Selected project in the left column of Plans panel.
    pub plans_project_selected: usize,
    /// Expanded phase index for the selected project (usize::MAX = none).
    pub plans_phase_expanded: usize,
    /// Flat selection index in the right-side phase/feature tree.
    pub plans_tree_selected: usize,
    /// True when focus is on the right (tree) pane; false = left (project list).
    pub plans_focus_right: bool,

    // Publish panel (item 98 + overhaul point 11)
    pub publish_tab: PublishTab,
    /// Cached brand profile files for the Brands tab.
    pub brand_profiles: Vec<(String, PathBuf)>,
    /// Selected brand profile index in the Brands tab.
    pub brand_selected: usize,

    // Hypervise sub-tabs (overhaul point 8)
    pub hypervise_sub: HyperviseSub,
    /// Loaded loop schedules for the Hypervise > Loops tab.
    pub loop_schedules: Vec<orrch_core::LoopSchedule>,
    /// Selected loop in the list.
    pub loop_selected: usize,

    // Analyze sub-tabs (overhaul point 12)
    pub analyze_tab: AnalyzeTab,
    /// Cached release notes markdown (regenerated when entering Packaging tab).
    pub release_notes_preview: Option<String>,
    /// Pre-release checklist results: (label, passed).
    pub checklist_results: Vec<(String, bool)>,
    /// Detected build targets for the Packaging tab.
    pub build_targets: Vec<orrch_core::release::BuildTarget>,
    /// Build results keyed by target index.
    pub build_results: Vec<orrch_core::release::BuildResult>,
    /// True while a build is in-progress (background thread pending).
    pub build_running: bool,
    /// Cached license report for the Compliance tab.
    pub license_report: Option<orrch_core::compliance::LicenseReport>,
    /// Cached copyright report for the Compliance tab.
    pub copyright_report: Option<orrch_core::compliance::CopyrightReport>,

    // Publish panel: Distribution (item 101)
    /// Per-platform publish status (populated on first entry to Distribution tab).
    pub distribution_status: Option<
        Vec<(
            orrch_core::release::DistributionPlatform,
            orrch_core::release::PlatformStatus,
        )>,
    >,
    /// Selected row in the Distribution tab table.
    pub distribution_selected: usize,

    // Publish panel: History (item 107)
    /// Cached release history list (populated on first entry to History tab).
    pub release_history: Option<Vec<orrch_core::release::ReleaseHistoryEntry>>,
    /// Selected row in the History tab list.
    pub history_selected: usize,

    // Publish panel: Marketing (item 105)
    /// Cached marketing metadata (populated on first entry to Marketing tab).
    pub marketing_metadata: Option<orrch_core::release::MarketingMetadata>,
    /// Scroll offset for the Marketing tab.
    pub marketing_scroll: u16,

    // Ideas panel
    pub ideas: Vec<orrch_core::vault::Idea>,
    pub idea_selected: usize,

    // Production panel
    pub production_versions: Vec<ProductionEntry>,
    pub production_selected: usize,

    // Nvim / external editor
    pub vim_request: Option<VimRequest>,
    pub pending_editors: Vec<PendingEditor>,

    // Feedback pipeline
    pub feedback_items: Vec<FeedbackItem>,
    pub feedback_selected: usize,

    // Routing
    pub routing_result: Vec<(String, PathBuf)>,

    // External session log viewer
    pub ext_log_scroll: usize,
    pub ext_log_cache: String,

    // Remote hosts
    pub remote_hosts: Vec<orrch_core::remote::RemoteHost>,
    pub remote_sessions: Vec<orrch_core::ExternalSession>, // sessions from remote machines

    // Retrospect
    pub error_stores: HashMap<String, ErrorStore>,
    pub solution_trackers: HashMap<String, SolutionTracker>,
    pub error_count: usize,
    pub last_notification: Option<(String, std::time::Instant)>,
    pub last_signals: HashMap<String, OutputSignal>,

    /// Last time the inbox maintenance tick ran (Task 27a).
    pub last_inbox_maintenance: std::time::Instant,

    /// Cached library root from `Config::library_dir` (Task 28).
    /// Distinct from `projects_dir/orrchestrator/library` which is used for
    /// project-local library content loaded at startup.
    pub library_dir: PathBuf,
    /// Configured git remote URL for the library repo (Task 28).
    /// When `None`, library sync key bindings are still visible but operations
    /// will no-op with a "no library_repo_url configured" status.
    pub library_repo_url: Option<String>,

    /// Target KWin output for orrchestrator-managed windows (e.g. "DP-2").
    /// Detected at startup from the current window's output, or set manually.
    pub target_output: Option<String>,

    // App menu
    pub app_menu_selected: usize,

    // Sessions tab
    pub managed_sessions: Vec<orrch_core::windows::ManagedSession>,
    pub session_tab_selected: usize,

    // New project wizard
    pub new_project_name: String,
    pub new_project_scope: orrch_core::Scope,
    pub new_project_temp: Temperature,
    pub new_project_error: Option<String>,

    // Connection manager wizard
    pub connection_presets: Vec<orrch_core::Connection>,
    pub connection_preset_idx: usize,
    pub connection_form: orrch_core::Connection,
    pub connection_edit_original: Option<String>,
    pub connection_form_error: Option<String>,

    // Action menu
    pub action_items: Vec<ActionItem>,
    pub action_selected: usize,
    pub action_return_sub: Option<Box<SubView>>, // where to return on Esc

    // Feedback confirmation
    pub confirm_routes: Vec<(String, PathBuf, bool)>, // (name, path, enabled)
    pub confirm_route_selected: usize,
    pub confirm_feedback_text: String,
    pub confirm_feedback_type: orrch_core::FeedbackType,

    /// Manual scroll offset (logical lines) for the active popup/modal, driven by
    /// PgUp/PgDn. Selection-based popups derive their own offset from the selected
    /// index and ignore this; it's for focus-less content popups. Reset to 0
    /// whenever a popup opens (see `reset_popup_scroll`).
    pub popup_scroll: usize,

    // Commit review
    pub commit_packages: Vec<CommitPackage>,
    pub commit_scroll: usize,
    pub commit_correction_text: String,
    pub commit_typing_correction: bool,
    pub commit_correction_session: Option<String>, // tmux session name

    // Workflow status (live agent tree in Hypervise panel)
    pub workflow_status: Option<orrch_core::WorkflowStatus>,

    // Intake review (instruction audit UI)
    pub intake_review: Option<orrch_core::IntakeReview>,
    pub intake_review_scroll_raw: u16,
    pub intake_review_scroll_opt: u16,
    pub intake_review_focus: IntakeReviewFocus,

    // Split-off nvim editors from the orrch-edit session
    pub split_off_editors: Vec<String>,

    // Audit trail expansion in Intentions panel (index of expanded idea, or None)
    pub ideas_audit_expanded: Option<usize>,

    // Workflow picker
    /// Available workflow scripts: (filename, display_name)
    pub workflow_choices: Vec<(String, String)>,
    /// Selected index in workflow picker
    pub workflow_picker_idx: usize,

    // Add Feature popup state (Task 47)
    pub add_feature_title: String,
    pub add_feature_desc: String,
    pub add_feature_field: usize, // 0=title, 1=desc

    // Add MCP Server form state (Task 62)
    pub add_mcp_name: String,
    pub add_mcp_desc: String,
    pub add_mcp_transport: usize, // 0=stdio, 1=sse
    pub add_mcp_command: String,  // command (stdio) or url (sse)
    pub add_mcp_args: String,     // space-separated args (stdio only)
    pub add_mcp_roles: String,    // comma-separated role names
    pub add_mcp_field: usize,     // 0=name, 1=desc, 2=transport, 3=command/url, 4=args, 5=roles

    /// Live `orrch-webedit` HTTP server, started on demand from the
    /// Design > Workforce tab via Ctrl+w (PLAN item 37). When `Some`, the
    /// server is running on the contained handle's `addr()`. Dropping `App`
    /// drops the handle which signals the worker thread to stop and joins it.
    pub webedit_server: Option<orrch_webedit::ServerHandle>,

    // Inline rename buffer (94a/94b/94c/94d — workforce + ideas + project + plan rename)
    pub rename_buffer: String,

    // Rollback advisory text to display after rollback (108)
    pub rollback_advisory: Option<String>,

    // 90e: whether the selected session row in ProjectDetail > Sessions is expanded
    pub session_detail_expanded: bool,

    // Steer input buffer — text typed into the Hypervise steer input box
    pub steer_buf: String,

    /// OPT-005: input buffer for the SetLogoPath popup
    pub logo_path_input: String,

    // Session log browser (Hypervise > L)
    pub session_logs: Vec<orrch_core::windows::SessionLogMeta>,
    pub session_logs_selected: usize,
    pub session_log_view: bool, // true = viewing head/tail of selected log
    pub session_log_scroll: usize, // line offset when viewing log

    /// Port the WebUI server is listening on, or None if not started.
    pub webui_port: Option<u16>,

    /// Public-facing URL for the WebUI (e.g. `https://orrchestrator.com`)
    /// when TLS is configured. Displayed in the Esc menu alongside the
    /// localhost URL. None when TLS is not configured.
    pub webui_public_url: Option<String>,

    /// Plaintext public HTTP URL (e.g. `http://0.0.0.0:80`) when the
    /// secondary public HTTP listener is enabled via
    /// `ORRCH_WEBUI_PUBLIC_HTTP_PORT`. Independent of `webui_public_url` —
    /// both can be present when TLS is layered on top of plaintext. Shown
    /// as a third URL row in the Esc menu.
    pub webui_public_http_url: Option<String>,

    /// Auth token required by non-localhost WebUI clients, when configured.
    /// Used to construct the bookmarkable login URL shown in the Esc menu.
    pub webui_token: Option<String>,

    /// Screen area occupied by the small WebUI availability indicator —
    /// captured during render so the mouse-click dispatcher can route a
    /// click on it to `open_webui()`. The URL itself is shown only in
    /// the Esc menu; this is just a clickable presence dot.
    pub webui_badge_area: Option<ratatui::layout::Rect>,

    /// Cached ANSI pane capture for the currently expanded Hypervise
    /// session. Refreshed by `draw_expanded_session` on a short cadence.
    pub expanded_pane_content: String,
    /// Last-capture timestamp for `expanded_pane_content`. Used to throttle
    /// `tmux capture-pane` invocations to ~10 Hz.
    pub expanded_pane_last_capture: Option<std::time::Instant>,
    /// First-Esc-press timestamp while in `SubView::ExpandedSession`. A
    /// second Esc within 500ms exits expanded mode; otherwise the first
    /// Esc is forwarded to the session.
    pub expanded_pending_esc: Option<std::time::Instant>,

    /// Hypervise inline-expand: which session names are currently expanded
    /// in-place under the Hypervise list. NOT a sub-view — the list keeps
    /// rendering, just with extra preview + prompt rows under each entry.
    pub session_inline_expanded: std::collections::HashSet<String>,
    /// Cursor position is on the inline prompt row of the currently-selected
    /// session (only meaningful when that session is in
    /// `session_inline_expanded`).
    pub session_focus_prompt: bool,
    /// User is actively typing into an inline prompt input (the row below
    /// an expanded session). Keystrokes accumulate into
    /// `session_prompt_buffer` until Enter (sends) or Esc (cancels).
    pub session_prompt_active: bool,
    /// Buffered text for the active inline prompt input.
    pub session_prompt_buffer: String,
    /// Char-index caret position into `session_prompt_buffer`.
    pub session_prompt_caret: usize,
    /// Per-session pane snapshot for inline-expand rendering. Refreshed at
    /// most ~10 Hz to avoid running `tmux capture-pane` every draw tick.
    /// Key = session name; Value = (last capture instant, ANSI pane text).
    pub inline_pane_cache: std::collections::HashMap<String, (std::time::Instant, String)>,
    /// Per-session vertical scroll offset for the inline-expand preview.
    /// Counts lines OFF THE BOTTOM (0 = newest content visible at the
    /// bottom of the viewport). Up arrow on an expanded session header
    /// increments this; Down decrements. Persisted per-session so a
    /// collapsed-and-re-expanded view keeps its place.
    pub session_preview_scroll: std::collections::HashMap<String, usize>,

    /// Per-session pulse tracker for the cockpit roster.
    /// Records the previous tick's output-byte count and the timestamp
    /// it last grew, so the roster can render a moving block glyph
    /// (▁▂▃▄▅▆▇█) for sessions actively producing output. Settles back
    /// to empty space after 2 seconds of silence.
    pub session_pulse: std::collections::HashMap<String, SessionPulse>,
}

/// Per-session pulse state — drives the moving block glyph in the
/// cockpit roster. See `App::session_pulse`.
#[derive(Debug, Clone, Copy)]
pub struct SessionPulse {
    /// Last observed output-byte count.
    pub last_len: usize,
    /// Wall-clock time of the most recent growth.
    pub last_growth: std::time::Instant,
    /// Animation tick used to cycle through the 8 block glyphs.
    pub tick: u8,
}

/// A versioned release entry for the Production panel.
#[derive(Debug, Clone)]
pub struct ProductionEntry {
    pub project_name: String,
    pub version: String,
    pub path: PathBuf,
    pub working: bool, // false = marked red
}

fn blank_connection_form() -> orrch_core::Connection {
    orrch_core::Connection {
        name: "custom".to_string(),
        kind: orrch_core::ConnectionKind::OpenAiCompatible,
        base_url: "https://example.com/v1".to_string(),
        api_key: String::new(),
        default_model: String::new(),
        rate_limit_rpm: 0,
        enabled: true,
    }
}

fn sanitize_connection_status(connection: &orrch_core::Connection, status: &str) -> String {
    let mut sanitized = status.to_string();
    if !connection.api_key.trim().is_empty() {
        sanitized = sanitized.replace(
            connection.api_key.trim(),
            &orrch_core::mask_key(connection.api_key.trim()),
        );
    }
    const MAX: usize = 180;
    if sanitized.chars().count() > MAX {
        let mut truncated = sanitized.chars().take(MAX).collect::<String>();
        truncated.push_str("...");
        truncated
    } else {
        sanitized
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let projects_dir = default_projects_dir();
        let all_projects = load_projects(&projects_dir);
        let mut facilities = Vec::new();
        let mut regular = Vec::new();
        for p in all_projects {
            if p.is_hyperfolder {
                facilities.push(p);
            } else {
                regular.push(p);
            }
        }
        let production_versions = scan_production(&regular);
        let vault = orrch_core::vault::vault_dir(&projects_dir);
        let ideas = orrch_core::vault::load_ideas(&vault);
        let feedback_items = orrch_core::load_feedback_items(&projects_dir);
        let deprecated_path = projects_dir.join("deprecated");
        let workforce_files = scan_md_dir(&projects_dir.join("orrchestrator").join("workforces"));
        let operation_files = scan_md_dir(&projects_dir.join("orrchestrator").join("operations"));
        let loaded_workforces = orrch_workforce::load_workforces(
            &projects_dir.join("orrchestrator").join("workforces"),
        );
        let library_root = projects_dir.join("orrchestrator").join("library");
        let library_models = orrch_library::load_models(&library_root.join("models"));
        let library_harnesses = orrch_library::load_harnesses(&library_root.join("harnesses"));
        let library_mcp_servers = orrch_library::load_all_mcp_servers(
            &library_root.join("mcp_servers"),
            Some(&projects_dir.join("orrchestrator")),
        );
        let library_skills = scan_skills_dir_filtered(&library_root.join("skills"));
        let library_tools = scan_md_dir(&library_root.join("tools"));
        let library_profiles = scan_md_dir(&library_root.join("profiles"));
        let library_pi_extensions =
            orrch_library::load_pi_extensions(&library_root.join("pi-extensions"));
        let valve_store = orrch_library::ValveStore::load();
        let mut usage_tracker = orrch_core::UsageTracker::new();
        usage_tracker.set_defaults();
        let connection_store = orrch_core::ConnectionStore::load().unwrap_or_default();
        let connection_presets = orrch_core::presets();
        let (connection_test_tx, connection_test_rx) = std_mpsc::channel();

        // Load Config once for library sync settings (Task 28).
        let config = orrch_core::Config::load();
        let cfg_library_dir = config.library_dir.clone();
        let cfg_library_repo_url = config.library_repo_url.clone();

        let mut app = Self {
            pm: ProcessManager::new(tx),
            panel: Panel::Oversee,
            sub: SubView::List,
            focus_depth: 1, // start at content level for Oversee panel
            should_quit: false,
            projects_dir,
            event_rx: rx,
            hot_indices: Vec::new(),
            cold_indices: Vec::new(),
            ignored_indices: Vec::new(),
            projects: regular,
            facilities,
            project_selected: 0,
            session_selected: 0,
            roadmap_selected: 0,
            roadmap_scroll: 0,
            expanded_projects: HashSet::new(),
            show_deprecated: false,
            hidden_scopes: config.hidden_scopes.clone(),
            scope_visibility_selected: 0,
            app_menu_selected: 0,
            managed_sessions: Vec::new(),
            session_tab_selected: 0,
            tree_expanded: HashMap::new(),
            tree_cache: HashMap::new(),
            tree_selected: 0,
            tree_browsing: false,
            tree_project: None,
            tree_preview: String::new(),
            design_sub: DesignSub::Intentions,
            spawn_project_idx: 0,
            spawn_goal_text: String::new(),
            spawn_goal_from_roadmap: None,
            spawn_agent_idx: 0,
            spawn_importance: orrch_core::Importance::default(),
            spawn_backend: BackendKind::Claude,
            spawn_engine_idx: 0,
            spawn_host_idx: 0,
            spawn_workforce_idx: 0,
            loaded_workforces,
            agent_profiles: load_agents(&agents_dir()),
            workforce_tab: WorkforceTab::Workflows,
            wf_selected: 0,
            wf_preview_scroll: 0,
            library_sub: LibrarySub::Fit,
            library_selected: 0,
            library_scroll: 0,
            library_preview_scroll: 0,
            fit_registry: orrch_hwfit::MachineRegistry::load(),
            fit_machine_idx: 0,
            fit_results: Vec::new(),
            fit_system: None,
            fit_row: 0,
            fit_probed_machine: None,
            library_models,
            library_harnesses,
            library_mcp_servers,
            library_skills,
            library_tools,
            library_profiles,
            library_pi_extensions,
            connection_store,
            connection_test_status: HashMap::new(),
            connection_test_tx,
            connection_test_rx,
            valve_store,
            usage_tracker,
            workforce_files,
            workforce_selected: 0,
            operation_files,
            operation_selected: 0,
            browser_parent_entries: Vec::new(),
            browser_parent_selected: 0,
            browser_child_entries: Vec::new(),
            browser_child_selected: 0,
            browser_in_child: false,
            browser_path: PathBuf::new(),
            browser_root: PathBuf::new(),
            browser_preview: String::new(),
            detail_focus: DetailFocus::SectionSelect,
            section_cursor: SectionCursor::Roadmap,
            devmap_phase_idx: usize::MAX,
            devmap_selected: 0,
            dep_parent_entries: orrch_core::list_directory(&deprecated_path),
            dep_parent_selected: 0,
            dep_child_entries: Vec::new(),
            dep_child_selected: 0,
            dep_in_child: false,
            dep_path: deprecated_path.clone(),
            dep_root: deprecated_path,
            dep_preview: String::new(),
            plans_project_indices: Vec::new(),
            plans_project_selected: 0,
            plans_phase_expanded: usize::MAX,
            plans_tree_selected: 0,
            plans_focus_right: false,
            publish_tab: PublishTab::Packaging,
            brand_profiles: Vec::new(), // populated in `new()` after self exists; see post-construction step below
            brand_selected: 0,
            hypervise_sub: HyperviseSub::Sessions,
            loop_schedules: Vec::new(), // populated post-construction
            loop_selected: 0,
            analyze_tab: AnalyzeTab::CodeReview,
            release_notes_preview: None,
            checklist_results: Vec::new(),
            build_targets: Vec::new(),
            build_results: Vec::new(),
            build_running: false,
            license_report: None,
            copyright_report: None,
            distribution_status: None,
            distribution_selected: 0,
            release_history: None,
            history_selected: 0,
            marketing_metadata: None,
            marketing_scroll: 0,
            ideas,
            idea_selected: 0,
            production_versions,
            production_selected: 0,
            vim_request: None,
            pending_editors: Vec::new(),
            feedback_items,
            feedback_selected: 0,
            routing_result: Vec::new(),
            ext_log_scroll: 0,
            ext_log_cache: String::new(),
            remote_hosts: orrch_core::remote::known_hosts(),
            remote_sessions: Vec::new(),
            error_stores: HashMap::new(),
            solution_trackers: HashMap::new(),
            error_count: 0,
            last_notification: None,
            last_signals: HashMap::new(),
            last_inbox_maintenance: std::time::Instant::now(),
            library_dir: cfg_library_dir,
            library_repo_url: cfg_library_repo_url,
            // Auto-detect: orrchestrator-managed windows go to whichever output is currently active
            target_output: detect_current_output(),
            new_project_name: String::new(),
            new_project_scope: orrch_core::Scope::Private,
            new_project_temp: Temperature::Hot,
            new_project_error: None,
            connection_presets,
            connection_preset_idx: 0,
            connection_form: blank_connection_form(),
            connection_edit_original: None,
            connection_form_error: None,
            action_items: Vec::new(),
            action_selected: 0,
            action_return_sub: None,
            confirm_routes: Vec::new(),
            confirm_route_selected: 0,
            confirm_feedback_text: String::new(),
            confirm_feedback_type: orrch_core::FeedbackType::Feedback,
            popup_scroll: 0,
            commit_packages: Vec::new(),
            commit_scroll: 0,
            commit_correction_text: String::new(),
            commit_typing_correction: false,
            commit_correction_session: None,
            workflow_status: None,
            intake_review: None,
            intake_review_scroll_raw: 0,
            intake_review_scroll_opt: 0,
            intake_review_focus: IntakeReviewFocus::Raw,
            split_off_editors: Vec::new(),
            ideas_audit_expanded: None,
            workflow_choices: Vec::new(),
            workflow_picker_idx: 0,
            add_feature_title: String::new(),
            add_feature_desc: String::new(),
            add_feature_field: 0,

            add_mcp_name: String::new(),
            add_mcp_desc: String::new(),
            add_mcp_transport: 0,
            add_mcp_command: String::new(),
            add_mcp_args: String::new(),
            add_mcp_roles: String::new(),
            add_mcp_field: 0,

            webedit_server: None,
            rename_buffer: String::new(),
            rollback_advisory: None,
            session_detail_expanded: false,
            steer_buf: String::new(),
            logo_path_input: String::new(),
            session_logs: Vec::new(),
            session_logs_selected: 0,
            session_log_view: false,
            session_log_scroll: 0,
            webui_port: None,
            webui_public_url: None,
            webui_public_http_url: None,
            webui_token: None,
            webui_badge_area: None,
            expanded_pane_content: String::new(),
            expanded_pane_last_capture: None,
            expanded_pending_esc: None,
            session_inline_expanded: std::collections::HashSet::new(),
            session_focus_prompt: false,
            session_prompt_active: false,
            session_prompt_buffer: String::new(),
            session_prompt_caret: 0,
            inline_pane_cache: std::collections::HashMap::new(),
            session_preview_scroll: std::collections::HashMap::new(),
            session_pulse: std::collections::HashMap::new(),
        };
        // Populate fields that need projects_dir AFTER struct construction
        // (struct moves projects_dir into self.projects_dir).
        app.brand_profiles = scan_md_dir(&app.projects_dir.join("orrchestrator").join("brands"));
        app.loop_schedules = orrch_core::load_loops(&app.projects_dir);
        app.categorize_projects();
        // Expand all projects by default so sessions are visible at a glance
        app.expanded_projects = (0..app.projects.len()).collect();
        // Check for orphaned nvim editor windows from a previous orrchestrator session.
        // Draft files persist on disk; the periodic reload will pick up any changes.
        let orphan_count = count_orphaned_editor_windows();
        if orphan_count > 0 {
            app.last_notification = Some((
                format!("Re-adopted {orphan_count} editor window(s) from previous session"),
                std::time::Instant::now(),
            ));
        }
        // Detect orphaned tmux windows from a previous unclean exit
        let orphans = orrch_core::windows::detect_orphaned_sessions();
        if !orphans.is_empty() {
            app.last_notification = Some((
                format!(
                    "{} orphaned tmux window(s) from last session detected",
                    orphans.len()
                ),
                std::time::Instant::now(),
            ));
        }
        app
    }

    /// Returns the focus depth at which content (list items) lives for the current panel state.
    /// Depths below this are navigable bar levels.
    pub fn content_depth(&self) -> usize {
        match self.panel {
            Panel::Design => match self.design_sub {
                DesignSub::Intentions => 2, // panel(0) → sub(1) → content(2)
                DesignSub::Workforce => 3,  // panel(0) → sub(1) → wf tabs(2) → content(3)
                DesignSub::Library => 3,    // panel(0) → sub(1) → lib tabs(2) → content(3)
                DesignSub::Plans => 2,      // panel(0) → sub(1) → content(2)
            },
            _ => 1, // panel(0) → content(1)
        }
    }

    pub fn reload_projects(&mut self) {
        let all = load_projects(&self.projects_dir);
        self.facilities.clear();
        self.projects.clear();
        for p in all {
            if p.is_hyperfolder {
                self.facilities.push(p);
            } else {
                self.projects.push(p);
            }
        }
        self.production_versions = scan_production(&self.projects);
        self.categorize_projects();
        // Expand any new projects that weren't in the set (preserves user collapses)
        for i in 0..self.projects.len() {
            self.expanded_projects.insert(i);
        }
    }

    /// Categorize projects into hot (active work) and cold (parked).
    /// Build the flat list mapping for the projects panel.
    pub fn build_list_map(&self) -> Vec<ListEntry> {
        let mut map = Vec::new();
        if !self.hot_indices.is_empty() {
            map.push(ListEntry::SectionHeader);
            for &idx in &self.hot_indices {
                map.push(ListEntry::Project(idx));
            }
        }
        if !self.cold_indices.is_empty() {
            map.push(ListEntry::SectionHeader);
            for &idx in &self.cold_indices {
                map.push(ListEntry::Project(idx));
            }
        }
        // Ignored section
        if !self.ignored_indices.is_empty() {
            map.push(ListEntry::SectionHeader);
            for &idx in &self.ignored_indices {
                map.push(ListEntry::Project(idx));
            }
        }
        // Production section
        if !self.production_versions.is_empty() {
            map.push(ListEntry::SectionHeader);
            for (i, _) in self.production_versions.iter().enumerate() {
                map.push(ListEntry::ProductionVersion(i));
            }
        }
        // Facilities section
        if !self.facilities.is_empty() || self.projects_dir.join("deprecated").is_dir() {
            map.push(ListEntry::SectionHeader);
            if self.projects_dir.join("deprecated").is_dir() {
                map.push(ListEntry::DeprecatedFolder);
            }
            for (fi, facility) in self.facilities.iter().enumerate() {
                map.push(ListEntry::Facility(fi));
                for (si, _) in facility.sub_projects.iter().enumerate() {
                    map.push(ListEntry::SubProject(fi, si));
                }
            }
        }
        map
    }

    /// Resolve the current project_selected (flat list index) to a project index.
    pub fn selected_project_index(&self) -> Option<usize> {
        let map = self.build_list_map();
        match map.get(self.project_selected) {
            Some(ListEntry::Project(idx)) => Some(*idx),
            _ => None,
        }
    }

    /// Snapshot current app state for the WebUI server.
    pub fn web_snapshot(&self) -> orrch_webui::WebAppState {
        // Query the current local terminal size so xterm.js can match it exactly.
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        orrch_webui::WebAppState {
            active_panel: format!("{:?}", self.panel).to_lowercase(),
            active_sub: format!("{:?}", self.sub).to_lowercase(),
            term_cols: cols,
            term_rows: rows,
            ideas: self
                .ideas
                .iter()
                .map(|i| orrch_webui::WebIdea {
                    filename: i.filename.clone(),
                    progress: i.pipeline.progress,
                    targets_count: i.pipeline.targets.len(),
                    submitted: i.pipeline.is_submitted(),
                    complete: i.pipeline.is_complete(),
                })
                .collect(),
            sessions: self
                .managed_sessions
                .iter()
                .map(|s| orrch_webui::WebSession {
                    name: s.name.clone(),
                    category: s.category.label().to_string(),
                    goal: String::new(),
                    attach_cmd: format!("tmux attach -t {}:{}", s.category.tmux_name(), s.name),
                })
                .collect(),
            projects: self
                .projects
                .iter()
                .map(|p| orrch_webui::WebProject {
                    name: p.name.clone(),
                    status: format!("{:?}", p.lifecycle_stage).to_lowercase(),
                })
                .collect(),
        }
    }

    pub fn categorize_projects(&mut self) {
        self.hot_indices.clear();
        self.cold_indices.clear();
        self.ignored_indices.clear();
        for (i, proj) in self.projects.iter().enumerate() {
            // VIS-001: skip projects whose scope is hidden.
            if self.hidden_scopes.contains(&proj.scope) {
                continue;
            }
            match proj.temperature {
                orrch_core::Temperature::Hot => self.hot_indices.push(i),
                orrch_core::Temperature::Cold => self.cold_indices.push(i),
                orrch_core::Temperature::Ignored => self.ignored_indices.push(i),
            }
        }
    }

    /// VIS-001: count of projects currently hidden by `hidden_scopes`.
    /// Used by the Oversee header `(N hidden)` badge.
    pub fn hidden_project_count(&self) -> usize {
        if self.hidden_scopes.is_empty() {
            return 0;
        }
        self.projects
            .iter()
            .filter(|p| self.hidden_scopes.contains(&p.scope))
            .count()
    }

    /// VIS-001: persist `hidden_scopes` to `~/.config/orrchestrator/config.json`.
    /// Reloads the existing config so we don't clobber other fields the user
    /// may have edited out-of-band.
    pub fn save_hidden_scopes(&self) {
        let mut cfg = orrch_core::Config::load();
        cfg.hidden_scopes = self.hidden_scopes.clone();
        if let Err(e) = cfg.save() {
            eprintln!("orrchestrator: failed to persist hidden_scopes: {e}");
        }
    }

    /// VIS-001: toggle visibility of a scope. Recomputes the visible-index
    /// caches and persists to disk.
    pub fn toggle_scope_visibility(&mut self, scope: orrch_core::Scope) {
        if self.hidden_scopes.contains(&scope) {
            self.hidden_scopes.remove(&scope);
        } else {
            self.hidden_scopes.insert(scope);
        }
        self.categorize_projects();
        // Selection may now point past end of visible list; clamp.
        let map_len = self.build_list_map().len();
        if map_len == 0 {
            self.project_selected = 0;
        } else if self.project_selected >= map_len {
            self.project_selected = map_len - 1;
        }
        self.save_hidden_scopes();
    }

    // ─── Inline Tree Methods ──────────────────────────────────────

    /// Build a flat list of tree nodes for a project, respecting expanded state.
    pub fn build_tree(&mut self, proj_idx: usize) -> Vec<TreeNode> {
        let proj_path = if let Some(p) = self.projects.get(proj_idx) {
            p.path.clone()
        } else {
            return Vec::new();
        };

        let expanded_dirs = self.tree_expanded.entry(proj_idx).or_default().clone();
        let mut nodes = Vec::new();
        self.build_tree_recursive(&proj_path, &proj_path, &expanded_dirs, 0, &mut nodes);
        nodes
    }

    fn build_tree_recursive(
        &self,
        dir: &Path,
        root: &Path,
        expanded: &HashSet<PathBuf>,
        depth: usize,
        out: &mut Vec<TreeNode>,
    ) {
        let entries = orrch_core::list_directory(dir);
        for entry in entries {
            let rel = entry
                .path
                .strip_prefix(root)
                .unwrap_or(&entry.path)
                .to_path_buf();
            let is_expanded = entry.is_dir && expanded.contains(&rel);
            out.push(TreeNode {
                name: entry.name.clone(),
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                depth,
                expanded: is_expanded,
                icon: entry.icon(),
                is_editable: entry.is_editable,
            });
            if is_expanded {
                self.build_tree_recursive(&entry.path, root, expanded, depth + 1, out);
            }
        }
    }

    /// Toggle expansion of a directory in the inline tree.
    pub fn tree_toggle_dir(&mut self, proj_idx: usize, dir_rel: &Path) {
        let dirs = self.tree_expanded.entry(proj_idx).or_default();
        if dirs.contains(dir_rel) {
            dirs.remove(dir_rel);
        } else {
            dirs.insert(dir_rel.to_path_buf());
        }
    }

    /// Update the tree preview for the currently selected node.
    pub fn update_tree_preview(&mut self, proj_idx: usize) {
        let nodes = self.build_tree(proj_idx);
        if let Some(node) = nodes.get(self.tree_selected) {
            if node.is_dir {
                let children = orrch_core::list_directory(&node.path);
                let dirs = children.iter().filter(|e| e.is_dir).count();
                self.tree_preview = format!(
                    "{} {}\n\n  Type: Directory\n  Contents: {} dirs, {} files",
                    node.icon,
                    node.name,
                    dirs,
                    children.len() - dirs,
                );
            } else if node.is_editable {
                let content = std::fs::read_to_string(&node.path).unwrap_or_default();
                let lines = content.lines().count();
                let preview: String = content.lines().take(30).collect::<Vec<_>>().join("\n");
                self.tree_preview = format!(
                    "{} {} ({} lines)\n\n{}",
                    node.icon, node.name, lines, preview,
                );
            } else {
                self.tree_preview = format!("{} {}", node.icon, node.name);
            }
        } else {
            self.tree_preview.clear();
        }
    }

    pub fn sessions_for_project(&self, project_path: &Path) -> Vec<&orrch_core::Session> {
        self.pm
            .sessions()
            .into_iter()
            .filter(|s| s.project_dir == project_path)
            .collect()
    }

    pub fn external_sessions_for_project(
        &self,
        project_path: &Path,
    ) -> Vec<&orrch_core::ExternalSession> {
        let path_str = project_path.to_string_lossy();
        let proj_name = project_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let mut sessions: Vec<&orrch_core::ExternalSession> = self
            .pm
            .external_sessions()
            .iter()
            .filter(|e| {
                e.project_dir == path_str.as_ref() || e.project_dir.starts_with(path_str.as_ref())
            })
            .collect();
        // Include remote sessions matching by project name (paths differ across machines)
        sessions.extend(
            self.remote_sessions
                .iter()
                .filter(|e| e.project_dir.ends_with(&format!("/{proj_name}"))),
        );
        sessions
    }

    /// Sessions at ~/projects/ root — admin/general sessions.
    pub fn admin_sessions(&self) -> Vec<&orrch_core::ExternalSession> {
        let projects_str = self.projects_dir.to_string_lossy();
        self.pm
            .external_sessions()
            .iter()
            .filter(|e| e.project_dir == projects_str.as_ref())
            .collect()
    }

    /// Get unique active goals (pipelines) for a project, with session count per goal.
    pub fn pipelines_for_project(&self, project_path: &Path) -> Vec<(String, usize, SessionState)> {
        let mut goal_map: HashMap<String, (usize, SessionState)> = HashMap::new();
        for s in self.pm.sessions() {
            if s.project_dir == project_path && s.state != SessionState::Dead {
                let goal = s.goal_display().to_string();
                let entry = goal_map.entry(goal).or_insert((0, s.state));
                entry.0 += 1;
                // Prioritize "worst" state: Waiting > Working > Idle
                if s.state == SessionState::Waiting {
                    entry.1 = SessionState::Waiting;
                }
            }
        }
        let mut pipelines: Vec<(String, usize, SessionState)> = goal_map
            .into_iter()
            .map(|(goal, (count, state))| (goal, count, state))
            .collect();
        pipelines.sort_by(|a, b| a.0.cmp(&b.0));
        pipelines
    }

    /// Check if a goal is already being worked on for a project.
    /// Returns the number of existing sessions with this goal.
    pub fn duplicate_goal_count(&self, project_path: &Path, goal: &str) -> usize {
        let goal_lower = goal.to_lowercase();
        self.pm
            .sessions()
            .iter()
            .filter(|s| {
                s.project_dir == project_path
                    && s.state != SessionState::Dead
                    && s.goal_display().to_lowercase() == goal_lower
            })
            .count()
    }

    pub fn active_session_count(&self, project_path: &Path) -> usize {
        let managed = self
            .pm
            .sessions()
            .iter()
            .filter(|s| s.project_dir == project_path && s.state != SessionState::Dead)
            .count();
        let external = self.external_sessions_for_project(project_path).len();
        managed + external
    }

    /// Spawn a Claude session as a tmux window in the orrch session.
    pub fn spawn_session(
        &mut self,
        project_dir: &Path,
        backend: BackendKind,
        goal: Option<&str>,
    ) -> Result<String> {
        self.spawn_session_named(project_dir, backend, goal, None)
    }

    /// ENG-006: resolve the engine for an in-flight spawn via the four
    /// precedence layers and return an OWNED `ModelEntry` (cloned to avoid
    /// borrowing `self.library_models` across the later `&mut self` spawn).
    /// Returns `None` when the resolver falls through to a builtin/unknown id —
    /// i.e. today's behavior (the harness uses its own default endpoint).
    ///
    /// The builtin fallback id is left empty so an all-`None` resolution
    /// produces a `Builtin` source with no matching `ModelEntry` → `None`,
    /// preserving the no-engine path unless a layer explicitly names an engine.
    fn resolve_spawn_engine(&self, project_dir: &Path) -> Option<orrch_library::ModelEntry> {
        let decision = self.spawn_engine_decision(project_dir);
        // Empty engine_id (Builtin / no-engine) → legacy no-engine spawn path.
        if decision.engine_id.is_empty() {
            return None;
        }
        self.library_models
            .iter()
            .find(|m| m.name == decision.engine_id)
            .cloned()
    }

    /// ENG-009: compute the full engine decision (id + winning layer + rationale)
    /// for a spawn. Collects the impure layer strings (session pick, agent
    /// standard/optimal, project default, global default) plus a session
    /// importance (default `Routine`; a future spawn-picker control lets the user
    /// bump to Important/Critical), then runs the pure `decide_engine`.
    fn spawn_engine_decision(&self, project_dir: &Path) -> orrch_core::EngineDecision {
        let session_pick = self.picked_engine_id();

        let agent_path = self
            .spawn_agent_idx
            .checked_sub(1)
            .and_then(|i| self.agent_profiles.get(i))
            .map(|p| p.path.clone());
        // Reads standard_engine/optimal_engine, falling back to legacy `engine:`.
        let (agent_standard, agent_optimal) = agent_path
            .as_deref()
            .map(orrch_core::agent_engine_pair)
            .unwrap_or((None, None));

        let project_default = orrch_core::project_default_engine(project_dir);
        let global_default = orrch_core::Config::load().default_engine;

        orrch_core::decide_engine(
            session_pick.as_deref(),
            agent_standard.as_deref(),
            agent_optimal.as_deref(),
            project_default.as_deref(),
            global_default.as_deref(),
            self.spawn_importance,
            "",
        )
    }

    /// ENG-006 UI hint: the engine the resolver would pick for the *default*
    /// (index-0) choice — i.e. ignoring the session picker, using agent-role /
    /// project / global-default layers. `None` when nothing names an engine
    /// (the harness uses its own default endpoint). Uses the currently-selected
    /// spawn project's dir for the project-default layer.
    pub fn resolved_default_engine_label(&self) -> Option<String> {
        let project_dir = self
            .projects
            .get(self.spawn_project_idx)
            .map(|p| p.path.clone());

        let agent_path = self
            .spawn_agent_idx
            .checked_sub(1)
            .and_then(|i| self.agent_profiles.get(i))
            .map(|p| p.path.clone());
        let (agent_standard, agent_optimal) = agent_path
            .as_deref()
            .map(orrch_core::agent_engine_pair)
            .unwrap_or((None, None));
        let project_default = project_dir
            .as_deref()
            .and_then(orrch_core::project_default_engine);
        let global_default = orrch_core::Config::load().default_engine;

        // Default-picker label ignores the session pick (passes None).
        let decision = orrch_core::decide_engine(
            None,
            agent_standard.as_deref(),
            agent_optimal.as_deref(),
            project_default.as_deref(),
            global_default.as_deref(),
            self.spawn_importance,
            "",
        );
        if decision.engine_id.is_empty() {
            None
        } else {
            Some(decision.engine_id)
        }
    }

    /// ENG-009: human-readable rationale for the engine the spawn picker will
    /// pre-select, shown next to the picker so the user sees WHY.
    pub fn spawn_engine_rationale(&self) -> Option<String> {
        let project_dir = self
            .projects
            .get(self.spawn_project_idx)
            .map(|p| p.path.clone())?;
        Some(self.spawn_engine_decision(&project_dir).rationale)
    }

    /// ENG-006: engine-aware spawn delegator. Validates the (harness, engine)
    /// pair via `engine_env` (surfacing incompatible-pair errors to the user),
    /// injects the engine's env vars into THIS process so the tmux child
    /// inherits them, then forwards to the legacy `spawn_session`. When `engine`
    /// is `None`, behaves identically to `spawn_session` (no env mutation).
    pub fn spawn_session_with_engine(
        &mut self,
        project_dir: &Path,
        backend: BackendKind,
        engine: Option<&orrch_library::ModelEntry>,
        goal: Option<&str>,
    ) -> Result<String> {
        if let Some(eng) = engine {
            // Validate compatibility and compute env-var injection. `engine_env`
            // rejects incompatible (harness, engine) pairs (e.g. Claude + an
            // OpenAI-only engine, Codex/Gemini + any non-CLI engine) — surface
            // that to the user instead of spawning a misconfigured session.
            match orrch_core::engine_env(backend, eng, |var| std::env::var(var).ok()) {
                Ok(pairs) => {
                    for (k, v) in pairs {
                        // SAFETY: single-threaded TUI event loop; no other thread
                        // is reading/writing the environment concurrently. Set
                        // before the tmux child forks so it inherits the engine
                        // endpoint env vars.
                        unsafe {
                            std::env::set_var(&k, &v);
                        }
                    }
                    self.notify(format!("Engine: {} ({})", eng.name, backend.label()));
                }
                Err(e) => {
                    let msg = format!(
                        "Engine '{}' incompatible with {}: {e}",
                        eng.name,
                        backend.label()
                    );
                    self.notify(msg.clone());
                    return Err(anyhow::anyhow!(msg));
                }
            }
        }
        self.spawn_session_named(project_dir, backend, goal, None)
    }

    /// Spawn a session with an optional caller-supplied session name. When
    /// `explicit_name` is `None`, the name is derived from the goal prefix
    /// (legacy behavior). When provided, the caller's name is used verbatim
    /// — this is critical for cases like rapid intake submissions where the
    /// goal prefix is identical across submissions and would otherwise
    /// cause `spawn_in_category` to kill in-flight sessions.
    pub fn spawn_session_named(
        &mut self,
        project_dir: &Path,
        backend: BackendKind,
        goal: Option<&str>,
        explicit_name: Option<&str>,
    ) -> Result<String> {
        // Check valve state — block spawn if provider valve is closed
        let provider = backend.provider_name();
        let (blocked, reason) = self.valve_store.check_provider(provider);
        if blocked {
            let msg = format!("{} blocked: {}", provider, reason);
            self.notify(msg.clone());
            return Err(anyhow::anyhow!(msg));
        }

        // Check throttle state
        if self.usage_tracker.is_throttled(provider) {
            let reason = self
                .usage_tracker
                .throttle_reason(provider)
                .unwrap_or("rate limited");
            let msg = format!("{} throttled: {}", provider, reason);
            self.notify(msg.clone());
            return Err(anyhow::anyhow!(msg));
        }

        let backend_cmd = match self.pm.backends.get_command(backend) {
            Some(cmd) => cmd,
            None => {
                self.notify(format!("{} not available", backend.label()));
                return Err(anyhow::anyhow!("{} not available", backend.label()));
            }
        };

        let proj_name = project_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let goal_display = goal.unwrap_or("continue development");
        let session_name: String = if let Some(name) = explicit_name {
            // Caller supplied a name — sanitize but otherwise use as-is.
            name.chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect()
        } else {
            // Legacy: derive from project name + first 25 chars of goal.
            format!(
                "{}-{}",
                proj_name,
                goal_display.chars().take(25).collect::<String>()
            )
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
        };

        match orrch_core::windows::spawn_tmux_session(
            project_dir,
            &backend_cmd,
            goal,
            &session_name,
        ) {
            Ok(window_name) => {
                // Start real-time session log
                let log_dir = self
                    .projects_dir
                    .join("orrchestrator")
                    .join(".session-logs");
                orrch_core::windows::start_session_log(
                    orrch_core::windows::SessionCategory::Dev,
                    &window_name,
                    goal,
                    &log_dir,
                );
                // Record usage event (JSONL persistence)
                let _ = self.usage_tracker.record(&UsageRecord {
                    timestamp: usage::iso_now(),
                    provider: backend.label().to_string(),
                    event: UsageEvent::SessionStart,
                    session_name: Some(window_name.clone()),
                    project: Some(proj_name.to_string()),
                    duration_secs: None,
                });
                // Record for throttle tracking (in-memory rolling window)
                self.usage_tracker.record_request(provider, 0);
                self.notify(format!(
                    "tmux:{} — {} {}",
                    window_name,
                    backend.label(),
                    goal_display
                ));
                Ok(format!("tmux:{window_name}"))
            }
            Err(e) => {
                self.notify(format!("Spawn failed: {e}"));
                Err(e)
            }
        }
    }

    pub fn notify(&mut self, msg: String) {
        self.last_notification = Some((msg, std::time::Instant::now()));
    }

    /// Launch the local web node editor (PLAN item 37).
    ///
    /// Resolves a workforces directory (prefers
    /// `<projects_dir>/orrchestrator/workforces` if it exists, else CWD), spins
    /// up `orrch_webedit::launch_webedit_server` on an ephemeral port, stores
    /// the handle on `self.webedit_server`, and tries to open the URL in the
    /// system default browser via `xdg-open`. Idempotent — if a server is
    /// already running it just re-notifies the URL.
    ///
    /// Wired to Ctrl+w in the Design > Workforce panel.
    /// Copy WebUI URL to clipboard and open it in the system browser.
    pub fn open_webui(&self) {
        if let Some(port) = self.webui_port {
            let url = format!("http://localhost:{port}");
            crate::editor::clipboard_set(&url);
            let _ = std::process::Command::new("xdg-open")
                .arg(&url)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }

    pub fn launch_webedit(&mut self) {
        if let Some(handle) = &self.webedit_server {
            let url = handle.url();
            self.notify(format!("web editor already running at {url}"));
            return;
        }

        // Prefer the orrchestrator project's workforces dir, else fall back
        // to CWD/workforces. The server tolerates a missing directory and
        // will surface the empty list to the browser.
        let preferred = self.projects_dir.join("orrchestrator").join("workforces");
        let dir = if preferred.exists() {
            preferred
        } else {
            std::env::current_dir()
                .map(|p| p.join("workforces"))
                .unwrap_or_else(|_| PathBuf::from("workforces"))
        };

        match orrch_webedit::launch_webedit_server(dir.clone(), 0) {
            Ok(handle) => {
                let url = handle.url();
                // Best-effort: open in default browser. Failure is fine —
                // the user still sees the URL in the notification.
                let _ = std::process::Command::new("xdg-open")
                    .arg(&url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                self.notify(format!("web editor running at {url} ({})", dir.display()));
                self.webedit_server = Some(handle);
            }
            Err(e) => {
                self.notify(format!("web editor failed to start: {e}"));
            }
        }
    }

    /// Initialize browser at a project root.
    pub fn browser_open(&mut self, root: &Path) {
        self.browser_root = root.to_path_buf();
        self.browser_path = root.to_path_buf();
        self.browser_parent_entries = orrch_core::list_directory(&self.browser_path);
        self.browser_parent_selected = 0;
        self.browser_in_child = false;
        self.browser_child_selected = 0;
        self.browser_refresh_child();
        self.browser_refresh_preview();
    }

    /// Refresh the child column based on parent selection.
    fn browser_refresh_child(&mut self) {
        if let Some(entry) = self
            .browser_parent_entries
            .get(self.browser_parent_selected)
        {
            if entry.is_dir {
                self.browser_child_entries = orrch_core::list_directory(&entry.path);
            } else {
                self.browser_child_entries.clear();
            }
        } else {
            self.browser_child_entries.clear();
        }
        self.browser_child_selected = 0;
    }

    /// Refresh the preview pane — shows file/dir details, not directory listings.
    fn browser_refresh_preview(&mut self) {
        let entry = if self.browser_in_child {
            self.browser_child_entries.get(self.browser_child_selected)
        } else {
            self.browser_parent_entries
                .get(self.browser_parent_selected)
        };

        let Some(entry) = entry else {
            self.browser_preview.clear();
            return;
        };

        if entry.is_dir {
            let children = orrch_core::list_directory(&entry.path);
            let dirs = children.iter().filter(|e| e.is_dir).count();
            let files = children.len() - dirs;
            self.browser_preview = format!(
                "{} {}\n\n  Type: Directory\n  Contents: {} dirs, {} files\n  Path: {}",
                entry.icon(),
                entry.name,
                dirs,
                files,
                entry.path.display()
            );
        } else if entry.is_editable {
            // Show file details + content preview
            let content =
                std::fs::read_to_string(&entry.path).unwrap_or_else(|e| format!("(error: {e})"));
            let line_count = content.lines().count();
            let preview: String = content.lines().take(40).collect::<Vec<_>>().join("\n");
            self.browser_preview = format!(
                "{} {}\n\n  Type: {}\n  Size: {}\n  Lines: {}\n  Path: {}\n\n{}",
                entry.icon(),
                entry.name,
                entry.type_label(),
                entry.size_display(),
                line_count,
                entry.path.display(),
                preview
            );
        } else {
            // Binary/non-editable — metadata only
            self.browser_preview = format!(
                "{} {}\n\n  Type: {}\n  Size: {}\n  Path: {}",
                entry.icon(),
                entry.name,
                entry.type_label(),
                entry.size_display(),
                entry.path.display()
            );
        }
    }

    fn dep_refresh_child(&mut self) {
        if let Some(entry) = self.dep_parent_entries.get(self.dep_parent_selected) {
            if entry.is_dir {
                self.dep_child_entries = orrch_core::list_directory(&entry.path);
            } else {
                self.dep_child_entries.clear();
            }
        } else {
            self.dep_child_entries.clear();
        }
        self.dep_child_selected = 0;
    }

    fn dep_refresh_preview(&mut self) {
        let entry = if self.dep_in_child {
            self.dep_child_entries.get(self.dep_child_selected)
        } else {
            self.dep_parent_entries.get(self.dep_parent_selected)
        };
        let Some(entry) = entry else {
            self.dep_preview.clear();
            return;
        };

        if entry.is_dir {
            let children = orrch_core::list_directory(&entry.path);
            let dirs = children.iter().filter(|e| e.is_dir).count();
            self.dep_preview = format!(
                "{} {}\n\n  Type: Directory\n  Contents: {} dirs, {} files\n  Path: {}",
                entry.icon(),
                entry.name,
                dirs,
                children.len() - dirs,
                entry.path.display()
            );
        } else if entry.is_editable {
            let content = std::fs::read_to_string(&entry.path).unwrap_or_default();
            let lines = content.lines().count();
            let preview: String = content.lines().take(40).collect::<Vec<_>>().join("\n");
            self.dep_preview = format!(
                "{} {}\n\n  Type: {}\n  Size: {}\n  Lines: {}\n\n{}",
                entry.icon(),
                entry.name,
                entry.type_label(),
                entry.size_display(),
                lines,
                preview
            );
        } else {
            self.dep_preview = format!(
                "{} {}\n\n  Type: {}\n  Size: {}",
                entry.icon(),
                entry.name,
                entry.type_label(),
                entry.size_display()
            );
        }
    }

    // ─── Event Processing ─────────────────────────────────────────

    pub fn process_events(&mut self) {
        while let Ok((name, status)) = self.connection_test_rx.try_recv() {
            self.connection_test_status.insert(name, status);
        }

        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        for event in events {
            match event {
                SessionEvent::Output { sid, data } => {
                    let project_dir = if let Some(session) = self.pm.get_session_mut(&sid) {
                        session.output_buffer.extend_from_slice(&data);
                        session.last_output_time = Some(std::time::Instant::now());
                        Some(session.project_dir.to_string_lossy().to_string())
                    } else {
                        None
                    };
                    if let Some(dir) = project_dir {
                        let text = String::from_utf8_lossy(&data);
                        let signal = analyze_output(&text);
                        if let Some(session) = self.pm.get_session_mut(&sid) {
                            let new_state = infer_state(session.last_output_time, &signal, 15.0);
                            if session.state != SessionState::Dead {
                                if new_state == SessionState::Waiting
                                    && session.state != SessionState::Waiting
                                {
                                    let name = session.display_name().to_string();
                                    self.last_notification = Some((
                                        format!("⚠ {name} needs input"),
                                        std::time::Instant::now(),
                                    ));
                                }
                                session.state = new_state;
                            }
                        }
                        self.last_signals.insert(sid.clone(), signal);
                        self.analyze_retrospect(&sid, &dir, &data);
                    }
                }
                SessionEvent::Died { sid } => {
                    // Record usage before marking dead
                    if let Some(session) = self.pm.get_session(&sid) {
                        let duration = session.started_at.elapsed().as_secs_f64();
                        let _ = self.usage_tracker.record(&UsageRecord {
                            timestamp: usage::iso_now(),
                            provider: session.backend.label().to_string(),
                            event: UsageEvent::SessionEnd,
                            session_name: Some(sid.clone()),
                            project: Some(
                                session
                                    .project_dir
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string(),
                            ),
                            duration_secs: Some(duration),
                        });
                    }
                    if let Some(session) = self.pm.get_session_mut(&sid) {
                        session.state = SessionState::Dead;
                    }
                    if let Some(session) = self.pm.get_session(&sid) {
                        let dir_key = session.project_dir.to_string_lossy().to_string();
                        if let Some(tracker) = self.solution_trackers.get_mut(&dir_key) {
                            tracker.on_session_end(&sid);
                        }
                    }
                    self.last_signals.remove(&sid);
                }
            }
        }
        self.pm.reap_children();
    }

    fn analyze_retrospect(&mut self, sid: &str, project_dir: &str, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        let errors = orrch_retrospect::extract_errors(&text);
        let mut notifications = Vec::new();
        let mut injectable = Vec::new();
        if !errors.is_empty() {
            if let Some(store) = self.error_stores.get_mut(project_dir) {
                for error_text in &errors {
                    let fp = orrch_retrospect::fingerprint(error_text);
                    let category = orrch_retrospect::classify_error(error_text);
                    let known_fix = store.get_resolution(&fp).map(|s| s.to_string());
                    store.append(orrch_retrospect::ErrorRecord::new(
                        fp.clone(),
                        category,
                        error_text.clone(),
                        sid.into(),
                        project_dir.into(),
                    ));
                    if let Some(fix) = known_fix {
                        notifications.push(format!("Known {}: injecting", category.label()));
                        injectable.push((
                            sid.to_string(),
                            format!(
                                "\n[orrchestrator] Known error ({}). Fix:\n{}\n",
                                category.label(),
                                &fix[..fix.len().min(200)]
                            ),
                        ));
                    } else {
                        notifications.push(format!("New error: {}", category.label()));
                    }
                }
            }
            if let Some(tracker) = self.solution_trackers.get_mut(project_dir) {
                for error_text in &errors {
                    tracker.on_error(sid, &orrch_retrospect::fingerprint(error_text));
                }
            }
            self.error_count += errors.len();
        } else if let (Some(store), Some(tracker)) = (
            self.error_stores.get_mut(project_dir),
            self.solution_trackers.get_mut(project_dir),
        ) {
            let resolved = tracker.on_output(sid, &text, store);
            if !resolved.is_empty() {
                notifications.push(format!("{} resolved", resolved.len()));
            }
        }
        for (target, hint) in injectable {
            let _ = self.pm.write_to_session(&target, hint.as_bytes());
        }
        if let Some(msg) = notifications.last() {
            self.last_notification = Some((msg.clone(), std::time::Instant::now()));
        }
    }

    // ─── Key Handling ─────────────────────────────────────────────

    /// Handle mouse scroll events.
    pub fn handle_scroll(&mut self, delta: i32) {
        match &self.sub {
            SubView::ExternalSessionView(_) => {
                if delta < 0 {
                    self.ext_log_scroll = self.ext_log_scroll.saturating_sub((-delta) as usize);
                } else {
                    self.ext_log_scroll += delta as usize;
                }
            }
            SubView::List => {
                // Scroll the project list
                if delta < 0 {
                    self.project_selected = self.project_selected.saturating_sub((-delta) as usize);
                } else {
                    let map = self.build_list_map();
                    let max = map.len().saturating_sub(1);
                    self.project_selected = (self.project_selected + delta as usize).min(max);
                }
            }
            SubView::ProjectDetail(_pidx) => {
                match self.detail_focus {
                    DetailFocus::SectionSelect => {
                        // Mouse scroll in SectionSelect: move section cursor
                        let sections: Vec<SectionCursor> = vec![
                            SectionCursor::Roadmap,
                            SectionCursor::Sessions,
                            SectionCursor::Browser,
                        ];
                        if let Some(pos) = sections.iter().position(|&s| s == self.section_cursor) {
                            if delta < 0 && pos > 0 {
                                self.section_cursor = sections[pos - 1];
                            } else if delta > 0 && pos + 1 < sections.len() {
                                self.section_cursor = sections[pos + 1];
                            }
                        }
                    }
                    DetailFocus::Roadmap => {
                        if delta < 0 {
                            self.roadmap_selected =
                                self.roadmap_selected.saturating_sub((-delta) as usize);
                        } else {
                            self.roadmap_selected += delta as usize;
                        }
                    }
                    DetailFocus::Sessions => {
                        if delta < 0 {
                            self.session_selected =
                                self.session_selected.saturating_sub((-delta) as usize);
                        } else {
                            self.session_selected += delta as usize;
                        }
                    }
                    DetailFocus::Browser => {
                        if self.browser_in_child {
                            if delta < 0 {
                                self.browser_child_selected = self
                                    .browser_child_selected
                                    .saturating_sub((-delta) as usize);
                            } else {
                                let max = self.browser_child_entries.len().saturating_sub(1);
                                self.browser_child_selected =
                                    (self.browser_child_selected + delta as usize).min(max);
                            }
                        } else {
                            if delta < 0 {
                                self.browser_parent_selected = self
                                    .browser_parent_selected
                                    .saturating_sub((-delta) as usize);
                            } else {
                                let max = self.browser_parent_entries.len().saturating_sub(1);
                                self.browser_parent_selected =
                                    (self.browser_parent_selected + delta as usize).min(max);
                            }
                            self.browser_refresh_child();
                        }
                        self.browser_refresh_preview();
                    }
                }
            }
            _ => {
                // Generic scroll for Design sub-panels
                if self.panel == Panel::Design {
                    match self.design_sub {
                        DesignSub::Workforce => {
                            let count = self.wf_items_for_tab().len();
                            if delta < 0 {
                                self.wf_selected =
                                    self.wf_selected.saturating_sub((-delta) as usize);
                            } else {
                                self.wf_selected = (self.wf_selected + delta as usize)
                                    .min(count.saturating_sub(1));
                            }
                            self.wf_preview_scroll = 0;
                        }
                        DesignSub::Library => {
                            let count = self.library_item_count();
                            if delta < 0 {
                                self.library_selected =
                                    self.library_selected.saturating_sub((-delta) as usize);
                            } else {
                                self.library_selected = (self.library_selected + delta as usize)
                                    .min(count.saturating_sub(1));
                            }
                            self.library_preview_scroll = 0;
                        }
                        DesignSub::Intentions => {
                            if delta < 0 {
                                self.idea_selected =
                                    self.idea_selected.saturating_sub((-delta) as usize);
                            } else {
                                self.idea_selected = (self.idea_selected + delta as usize)
                                    .min(self.ideas.len().saturating_sub(1));
                            }
                        }
                        DesignSub::Plans => {
                            if self.plans_focus_right {
                                let proj_idx = self.plans_current_project_idx();
                                let total = self.plans_flat_count(proj_idx);
                                if delta < 0 {
                                    self.plans_tree_selected =
                                        self.plans_tree_selected.saturating_sub((-delta) as usize);
                                } else if total > 0 {
                                    self.plans_tree_selected = (self.plans_tree_selected
                                        + delta as usize)
                                        .min(total.saturating_sub(1));
                                }
                            } else {
                                let count = self.plans_project_indices.len();
                                if delta < 0 {
                                    self.plans_project_selected = self
                                        .plans_project_selected
                                        .saturating_sub((-delta) as usize);
                                } else if count > 0 {
                                    self.plans_project_selected = (self.plans_project_selected
                                        + delta as usize)
                                        .min(count.saturating_sub(1));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<()> {
        // Shift+Left/Right always switches panels (from any list view), landing at content depth
        if self.sub == SubView::List && modifiers.contains(KeyModifiers::SHIFT) {
            match code {
                KeyCode::Left => {
                    self.panel = self.panel.prev();
                    self.focus_depth = self.content_depth();
                    return Ok(());
                }
                KeyCode::Right => {
                    self.panel = self.panel.next();
                    self.focus_depth = self.content_depth();
                    return Ok(());
                }
                _ => {}
            }
        }

        // Intake review Esc: close review without making a decision
        if code == KeyCode::Esc && self.intake_review.is_some() && self.sub == SubView::List {
            self.intake_review = None;
            self.intake_review_scroll_raw = 0;
            self.intake_review_scroll_opt = 0;
            return Ok(());
        }

        // Ctrl+w in Design > Workforce: launch the local web node editor
        // (PLAN item 37). Idempotent — re-pressing while running re-shows
        // the URL. Handled here so it works at any focus depth within the
        // Workforce panel.
        if modifiers.contains(KeyModifiers::CONTROL)
            && code == KeyCode::Char('w')
            && self.panel == Panel::Design
            && self.design_sub == DesignSub::Workforce
            && self.sub == SubView::List
        {
            self.launch_webedit();
            return Ok(());
        }

        // Ctrl+U: open WebUI in browser + copy URL to clipboard (global, any panel)
        if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('u') {
            self.open_webui();
            return Ok(());
        }

        // Hypervise expanded full-screen view: keys go to the prompt buffer
        // by default, with double-Left to exit. Handled before any global
        // key remapping (j/k aliases, Esc-opens-menu, etc) so typed
        // characters reach the buffer verbatim.
        if matches!(self.sub, SubView::ExpandedSession(_)) {
            let name = if let SubView::ExpandedSession(ref n) = self.sub {
                n.clone()
            } else {
                String::new()
            };
            return self.handle_expanded_session_key(code, modifiers, name);
        }

        // Global Esc: from List views opens app menu, from app menu closes it
        if code == KeyCode::Esc {
            match &self.sub {
                SubView::List => {
                    if !self.tree_browsing {
                        self.app_menu_selected = 0;
                        self.sub = SubView::AppMenu;
                        return Ok(());
                    }
                    // tree_browsing Esc is handled in key_inside_project
                }
                SubView::AppMenu => {
                    self.sub = SubView::List;
                    return Ok(());
                }
                _ => {} // other subviews handle Esc themselves
            }
        }

        // Normalize nvim navigation keys to arrows (except in text inputs)
        let typing_text = matches!(
            self.sub,
            SubView::SpawnGoal
                | SubView::NewProjectName
                | SubView::ConnectionName
                | SubView::ConnectionBaseUrl
                | SubView::ConnectionApiKey
                | SubView::ConnectionModel
                | SubView::ConnectionRateLimit
                | SubView::AddFeature(_)
                | SubView::AddMcpServer
                | SubView::RenameWorkforce(_)
                | SubView::RenameIdea(_)
                | SubView::RenameProject(_)
                | SubView::RenamePlanFeature { .. }
                | SubView::RenameFile { .. }
                | SubView::SteerSession(_)
                | SubView::SetLogoPath(_)
        ) || self.commit_typing_correction
            || self.session_prompt_active;
        let key = if !typing_text {
            match code {
                KeyCode::Char('j') => KeyCode::Down,
                KeyCode::Char('k') => KeyCode::Up,
                KeyCode::Char('h') => KeyCode::Left,
                KeyCode::Char('l') => KeyCode::Right,
                other => other,
            }
        } else {
            code
        };

        // Multi-level focus navigation: each tab bar is a navigable level
        if self.sub == SubView::List && self.focus_depth < self.content_depth() {
            let handled = match self.focus_depth {
                // Level 0: Panel bar (Design/Oversee/Hypervise/Analyze/Publish)
                0 => match key {
                    KeyCode::Left => {
                        self.panel = self.panel.prev();
                        true
                    }
                    KeyCode::Right => {
                        self.panel = self.panel.next();
                        true
                    }
                    KeyCode::Down | KeyCode::Enter => {
                        self.focus_depth = 1;
                        true
                    }
                    KeyCode::Char('q') => {
                        self.should_quit = true;
                        true
                    }
                    _ => false,
                },
                // Level 1: Design sub-bar (Intentions/Workforce/Library)
                1 if self.panel == Panel::Design => match key {
                    KeyCode::Left => {
                        self.design_sub = self.design_sub.prev();
                        true
                    }
                    KeyCode::Right => {
                        self.design_sub = self.design_sub.next();
                        true
                    }
                    KeyCode::Up => {
                        self.focus_depth = 0;
                        true
                    }
                    KeyCode::Down | KeyCode::Enter => {
                        // Drop to next level (sub-sub bar or content, depending on design_sub)
                        self.focus_depth = 2;
                        true
                    }
                    KeyCode::Char('q') => {
                        self.should_quit = true;
                        true
                    }
                    _ => false,
                },
                // Level 2: Workforce sub-tabs or Library sub-tabs
                2 if self.panel == Panel::Design => match self.design_sub {
                    DesignSub::Workforce => match key {
                        KeyCode::Left => {
                            self.workforce_tab = self.workforce_tab.prev();
                            self.wf_selected = 0;
                            self.wf_preview_scroll = 0;
                            true
                        }
                        KeyCode::Right => {
                            self.workforce_tab = self.workforce_tab.next();
                            self.wf_selected = 0;
                            self.wf_preview_scroll = 0;
                            true
                        }
                        KeyCode::Up => {
                            self.focus_depth = 1;
                            true
                        }
                        KeyCode::Down | KeyCode::Enter => {
                            self.focus_depth = 3;
                            true
                        }
                        KeyCode::Char('q') => {
                            self.should_quit = true;
                            true
                        }
                        _ => false,
                    },
                    DesignSub::Library => match key {
                        KeyCode::Left => {
                            self.library_sub = self.library_sub.prev();
                            self.library_selected = 0;
                            self.library_preview_scroll = 0;
                            true
                        }
                        KeyCode::Right => {
                            self.library_sub = self.library_sub.next();
                            self.library_selected = 0;
                            self.library_preview_scroll = 0;
                            true
                        }
                        KeyCode::Up => {
                            self.focus_depth = 1;
                            true
                        }
                        KeyCode::Down | KeyCode::Enter => {
                            self.focus_depth = 3;
                            true
                        }
                        KeyCode::Char('q') => {
                            self.should_quit = true;
                            true
                        }
                        _ => false,
                    },
                    _ => false, // Intentions has no level 2 bar
                },
                _ => false,
            };
            if handled {
                return Ok(());
            }
            // Unhandled key at a bar level: drop to content and process it there
            self.focus_depth = self.content_depth();
        }

        // Generic popup scrolling. Focus-less content popups scroll with
        // PgUp/PgDn via `popup_scroll`; selection/form popups derive their own
        // offset from the selected index and ignore it. Reset to 0 whenever no
        // popup is open so each popup opens scrolled to the top. No popup
        // handler consumes PgUp/PgDn, so intercepting them here is conflict-free.
        if self.sub.is_popup() {
            const POPUP_PAGE: usize = 5;
            match key {
                KeyCode::PageUp => {
                    self.popup_scroll = self.popup_scroll.saturating_sub(POPUP_PAGE);
                    return Ok(());
                }
                KeyCode::PageDown => {
                    self.popup_scroll = self.popup_scroll.saturating_add(POPUP_PAGE);
                    return Ok(());
                }
                _ => {}
            }
        } else {
            self.popup_scroll = 0;
        }

        match &self.sub {
            SubView::List => match self.panel {
                Panel::Design => self.key_design(key),
                Panel::Oversee => self.key_projects(key),
                Panel::Hypervise => {
                    if self.session_log_view {
                        self.key_session_log_browser(key)
                    } else {
                        // Sub-tab nav (Tab cycles Sessions → Loops → TokenUsage).
                        if key == KeyCode::Tab {
                            self.hypervise_sub = self.hypervise_sub.next();
                            return Ok(());
                        }
                        if key == KeyCode::BackTab {
                            self.hypervise_sub = self.hypervise_sub.prev();
                            return Ok(());
                        }
                        match self.hypervise_sub {
                            HyperviseSub::Sessions => self.key_sessions_tab(key),
                            HyperviseSub::Loops => self.key_hypervise_loops(key),
                            HyperviseSub::Voice => self.key_voice_tab(key),
                            HyperviseSub::TokenUsage => self.key_placeholder(key),
                        }
                    }
                }
                Panel::Analyze => {
                    if key == KeyCode::Tab {
                        self.analyze_tab = self.analyze_tab.next();
                        return Ok(());
                    }
                    if key == KeyCode::BackTab {
                        self.analyze_tab = self.analyze_tab.prev();
                        return Ok(());
                    }
                    self.key_placeholder(key)
                }
                Panel::Publish => self.key_publish(key),
            },
            SubView::ProjectDetail(_) => self.key_project_detail(key),
            SubView::SessionFocus(_) => self.key_session_focus(key),
            SubView::ExternalSessionView(_) => self.key_external_session_view(key),
            SubView::SpawnGoal => self.key_spawn_goal(key, modifiers),
            SubView::SpawnWorkforce => self.key_spawn_workforce(key),
            SubView::SpawnAgent => self.key_spawn_agent(key),
            SubView::SpawnBackend => self.key_spawn_backend(key),
            SubView::SpawnEngine => self.key_spawn_engine(key),
            SubView::SpawnHost => self.key_spawn_host(key),
            SubView::RoutingSummary => self.key_routing_summary(key),
            SubView::ConfirmDeprecate(idx) => {
                let idx = *idx;
                self.key_confirm_deprecate(key, idx)
            }
            SubView::ConfirmComplete(idx) => {
                let idx = *idx;
                self.key_confirm_complete(key, idx)
            }
            SubView::ConfirmDeleteFeedback(idx) => {
                let idx = *idx;
                self.key_confirm_delete_feedback(key, idx)
            }
            SubView::DeprecatedBrowser => self.key_deprecated_browser(key),
            SubView::AppMenu => self.key_app_menu(key),
            SubView::ActionMenu => self.key_action_menu(key),
            SubView::ConfirmDeleteDeprecated => self.key_confirm_delete_deprecated(key),
            SubView::CommitReview(idx) => {
                let idx = *idx;
                self.key_commit_review(key, idx)
            }
            SubView::CommitCorrecting(idx) => {
                let idx = *idx;
                self.key_commit_correcting(key, idx)
            }
            SubView::NewProjectName => self.key_new_project_name(key),
            SubView::NewProjectScope => self.key_new_project_scope(key),
            SubView::NewProjectConfirm => self.key_new_project_confirm(key),
            SubView::ConnectionPreset => self.key_connection_preset(key),
            SubView::ConnectionName => self.key_connection_name(key),
            SubView::ConnectionBaseUrl => self.key_connection_base_url(key),
            SubView::ConnectionApiKey => self.key_connection_api_key(key),
            SubView::ConnectionModel => self.key_connection_model(key),
            SubView::ConnectionRateLimit => self.key_connection_rate_limit(key),
            SubView::ConnectionConfirm => self.key_connection_confirm(key),
            SubView::ConfirmDeleteConnection => self.key_confirm_delete_connection(key),
            SubView::FeedbackConfirm(idx) => {
                let idx = *idx;
                self.key_feedback_confirm(key, idx)
            }
            SubView::WorkflowPicker => self.key_workflow_picker(key),
            SubView::AddFeature(pidx) => {
                let pidx = *pidx;
                self.key_add_feature(key, pidx)
            }
            SubView::AddMcpServer => self.key_add_mcp_server(key),
            SubView::RenameWorkforce(idx) => {
                let idx = *idx;
                self.key_rename_workforce(key, idx)
            }
            SubView::RenameIdea(idx) => {
                let idx = *idx;
                self.key_rename_idea(key, idx)
            }
            SubView::ConfirmRollback => self.key_confirm_rollback(key),
            SubView::ConfirmKillSession(_) => self.key_confirm_kill_session(key),
            SubView::RenameProject(idx) => {
                let idx = *idx;
                self.key_rename_project(key, idx)
            }
            SubView::RenamePlanFeature {
                phase_idx,
                feat_idx,
            } => {
                let (pi, fi) = (*phase_idx, *feat_idx);
                self.key_rename_plan_feature(key, pi, fi)
            }
            SubView::RenameFile { proj_idx, tree_idx } => {
                let (pi, ti) = (*proj_idx, *tree_idx);
                self.key_rename_file(key, pi, ti)
            }
            SubView::SteerSession(idx) => {
                let idx = *idx;
                self.key_steer_session(key, idx)
            }
            SubView::SetLogoPath(idx) => {
                let idx = *idx;
                self.key_set_logo_path(key, idx)
            }
            // ExpandedSession is intercepted in handle_key before the j/k/h/l
            // remap; it never reaches this dispatch table.
            SubView::ExpandedSession(_) => Ok(()),
            SubView::ScopeVisibility => self.key_scope_visibility(key),
        }
    }

    /// VIS-001: keypress handler for the scope-visibility toggle popup.
    fn key_scope_visibility(&mut self, key: KeyCode) -> Result<()> {
        let n = orrch_core::Scope::ALL.len();
        match key {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('V') => {
                self.sub = SubView::List;
            }
            KeyCode::Up => {
                self.scope_visibility_selected = if self.scope_visibility_selected == 0 {
                    n - 1
                } else {
                    self.scope_visibility_selected - 1
                };
            }
            KeyCode::Down | KeyCode::Tab => {
                self.scope_visibility_selected = (self.scope_visibility_selected + 1) % n;
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let scope = orrch_core::Scope::ALL[self.scope_visibility_selected];
                self.toggle_scope_visibility(scope);
            }
            _ => {}
        }
        Ok(())
    }

    fn key_deprecated_browser(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Esc => {
                self.sub = SubView::List;
                return Ok(());
            }
            KeyCode::Up => {
                if self.dep_in_child {
                    self.dep_child_selected = self.dep_child_selected.saturating_sub(1);
                } else if self.dep_parent_selected == 0 {
                    self.sub = SubView::List;
                    return Ok(());
                } else {
                    self.dep_parent_selected -= 1;
                    self.dep_refresh_child();
                }
                self.dep_refresh_preview();
            }
            KeyCode::Down => {
                if self.dep_in_child {
                    if !self.dep_child_entries.is_empty()
                        && self.dep_child_selected < self.dep_child_entries.len() - 1
                    {
                        self.dep_child_selected += 1;
                    }
                } else if !self.dep_parent_entries.is_empty()
                    && self.dep_parent_selected < self.dep_parent_entries.len() - 1
                {
                    self.dep_parent_selected += 1;
                    self.dep_refresh_child();
                }
                self.dep_refresh_preview();
            }
            KeyCode::Right => {
                if self.dep_in_child {
                    if let Some(entry) =
                        self.dep_child_entries.get(self.dep_child_selected).cloned()
                        && entry.is_dir
                    {
                        self.dep_path = entry.path;
                        self.dep_parent_entries = orrch_core::list_directory(&self.dep_path);
                        self.dep_parent_selected = 0;
                        self.dep_in_child = false;
                        self.dep_refresh_child();
                    }
                } else if !self.dep_child_entries.is_empty() {
                    self.dep_in_child = true;
                }
                self.dep_refresh_preview();
            }
            KeyCode::Left => {
                if self.dep_in_child {
                    self.dep_in_child = false;
                } else if self.dep_path != self.dep_root
                    && let Some(parent) = self.dep_path.parent()
                {
                    self.dep_path = parent.to_path_buf();
                    self.dep_parent_entries = orrch_core::list_directory(&self.dep_path);
                    self.dep_parent_selected = 0;
                    self.dep_in_child = false;
                    self.dep_refresh_child();
                }
                self.dep_refresh_preview();
            }
            KeyCode::Enter => {
                let entry = if self.dep_in_child {
                    self.dep_child_entries.get(self.dep_child_selected).cloned()
                } else {
                    self.dep_parent_entries
                        .get(self.dep_parent_selected)
                        .cloned()
                };
                if let Some(entry) = entry {
                    if entry.is_dir {
                        self.dep_path = entry.path;
                        self.dep_parent_entries = orrch_core::list_directory(&self.dep_path);
                        self.dep_parent_selected = 0;
                        self.dep_in_child = false;
                        self.dep_refresh_child();
                        self.dep_refresh_preview();
                    } else if entry.is_editable {
                        // Full file view in preview (read-only for deprecated)
                        self.dep_preview = std::fs::read_to_string(&entry.path).unwrap_or_default();
                    }
                }
            }
            KeyCode::Char('d') => {
                // Delete a deprecated project (only at top level of deprecated/)
                if !self.dep_in_child
                    && self.dep_path == self.dep_root
                    && let Some(entry) = self.dep_parent_entries.get(self.dep_parent_selected)
                    && entry.is_dir
                {
                    self.sub = SubView::ConfirmDeleteDeprecated;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn key_confirm_delete_deprecated(&mut self, key: KeyCode) -> Result<()> {
        if (key == KeyCode::Char('y') || key == KeyCode::Char('Y'))
            && let Some(entry) = self.dep_parent_entries.get(self.dep_parent_selected)
        {
            let name = entry.name.clone();
            let path = entry.path.clone();
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {
                    self.dep_parent_entries = orrch_core::list_directory(&self.dep_root);
                    self.dep_parent_selected = self
                        .dep_parent_selected
                        .min(self.dep_parent_entries.len().saturating_sub(1));
                    self.dep_refresh_child();
                    self.dep_refresh_preview();
                    self.notify(format!("Permanently deleted deprecated/{name}"));
                }
                Err(e) => self.notify(format!("Delete failed: {e}")),
            }
        }
        self.sub = SubView::DeprecatedBrowser;
        Ok(())
    }

    fn key_design(&mut self, key: KeyCode) -> Result<()> {
        // Bar-level navigation (Left/Right for sub-tabs) is handled in handle_key focus dispatch.
        // This only runs at content depth.
        match self.design_sub {
            DesignSub::Intentions => self.key_design_project(key),
            DesignSub::Workforce => self.key_design_workforce(key),
            DesignSub::Library => self.key_library(key),
            DesignSub::Plans => self.key_design_plans(key),
        }
    }

    fn key_design_project(&mut self, key: KeyCode) -> Result<()> {
        // Project Design merges Ideas + Feedback functionality.
        // For now, delegate to the ideas view (feedback items are also accessible via 'f').
        self.key_ideas(key)
    }

    // ─── Design > Plans key handler (INS-001) ───────────────────────────

    fn key_design_plans(&mut self, key: KeyCode) -> Result<()> {
        // Lazily populate project indices on first entry
        if self.plans_project_indices.is_empty() {
            self.plans_refresh_project_list();
        }

        if !self.plans_focus_right {
            // Left pane: project list
            let count = self.plans_project_indices.len();
            match key {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Up => {
                    if self.plans_project_selected == 0 {
                        self.focus_depth = self.content_depth() - 1;
                    } else {
                        self.plans_project_selected -= 1;
                        self.plans_phase_expanded = usize::MAX;
                        self.plans_tree_selected = 0;
                    }
                }
                KeyCode::Down => {
                    if count > 0 {
                        self.plans_project_selected =
                            (self.plans_project_selected + 1).min(count - 1);
                        self.plans_phase_expanded = usize::MAX;
                        self.plans_tree_selected = 0;
                    }
                }
                KeyCode::Enter | KeyCode::Right => {
                    if count > 0 {
                        self.plans_focus_right = true;
                        self.plans_tree_selected = 0;
                    }
                }
                KeyCode::Char('r') => self.plans_refresh_project_list(),
                _ => {}
            }
        } else {
            // Right pane: phase/feature tree
            let proj_idx = self.plans_current_project_idx();
            let total = self.plans_flat_count(proj_idx);

            match key {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Esc | KeyCode::Left => {
                    // If on a feature inside an expanded phase, collapse; else go back to project list
                    if let Some((is_phase, _, _)) =
                        self.plans_item_at(proj_idx, self.plans_tree_selected)
                    {
                        if !is_phase {
                            // We're on a feature — just go back to left pane
                            self.plans_focus_right = false;
                        } else {
                            self.plans_focus_right = false;
                        }
                    } else {
                        self.plans_focus_right = false;
                    }
                }
                KeyCode::Up => {
                    if self.plans_tree_selected == 0 {
                        self.focus_depth = self.content_depth() - 1;
                    } else {
                        self.plans_tree_selected -= 1;
                    }
                }
                KeyCode::Down => {
                    if total > 0 {
                        self.plans_tree_selected =
                            (self.plans_tree_selected + 1).min(total.saturating_sub(1));
                    }
                }
                KeyCode::Enter => {
                    // Toggle phase expansion / cycle feature status
                    if let Some((is_phase, phase_idx, _feat_idx)) =
                        self.plans_item_at(proj_idx, self.plans_tree_selected)
                        && is_phase
                    {
                        if self.plans_phase_expanded == phase_idx {
                            self.plans_phase_expanded = usize::MAX;
                        } else {
                            self.plans_phase_expanded = phase_idx;
                        }
                    }
                }
                KeyCode::Char('v') => {
                    // Mark feature as verified
                    self.plans_mark_verified(proj_idx);
                }
                KeyCode::Char('s') => {
                    // Cycle feature status forward
                    self.plans_cycle_status(proj_idx, true);
                }
                KeyCode::Char('S') => {
                    // Cycle feature status backward
                    self.plans_cycle_status(proj_idx, false);
                }
                KeyCode::Char('k') | KeyCode::Char('K') => {
                    // Move feature up in plan
                    self.plans_move_feature(proj_idx, orrch_core::MoveDirection::Up);
                }
                KeyCode::Char('j') | KeyCode::Char('J') => {
                    // Move feature down in plan
                    self.plans_move_feature(proj_idx, orrch_core::MoveDirection::Down);
                }
                KeyCode::Char('d') => {
                    // Deprecate/defer feature
                    self.plans_set_status(proj_idx, orrch_core::FeatureStatus::Deprecated);
                }
                KeyCode::Char('e') => {
                    // Edit feature in nvim
                    self.plans_edit_in_vim(proj_idx);
                }
                KeyCode::Char('r') | KeyCode::F(2) => {
                    // 94d / OPT-014: if on a feature, open rename dialog; otherwise refresh
                    if let Some((false, phase_idx, feat_idx)) =
                        self.plans_item_at(proj_idx, self.plans_tree_selected)
                    {
                        let title = proj_idx.and_then(|idx| {
                            self.projects
                                .get(idx)?
                                .plan_phases
                                .get(phase_idx)?
                                .features
                                .get(feat_idx)
                                .map(|f| f.title.clone())
                        });
                        if let Some(t) = title {
                            self.rename_buffer = t;
                            self.sub = SubView::RenamePlanFeature {
                                phase_idx,
                                feat_idx,
                            };
                        } else {
                            self.plans_reload_project(proj_idx);
                        }
                    } else {
                        self.plans_reload_project(proj_idx);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Rebuild the list of project indices that have PLAN.md files.
    ///
    /// A project appears in the Plans panel if it has a plan file at all —
    /// even if the parser couldn't extract any phases. This way users can
    /// still open and edit plans that use non-checkbox bullet formats, and
    /// every project that was created with a scaffolded PLAN.md is visible
    /// from the moment it exists.
    pub fn plans_refresh_project_list(&mut self) {
        self.plans_project_indices = self
            .projects
            .iter()
            .enumerate()
            .filter(|(_, p)| p.has_plan)
            .map(|(i, _)| i)
            .collect();
        if self.plans_project_selected >= self.plans_project_indices.len() {
            self.plans_project_selected = 0;
        }
    }

    /// Get the actual project index for the currently selected plans project.
    pub fn plans_current_project_idx(&self) -> Option<usize> {
        self.plans_project_indices
            .get(self.plans_project_selected)
            .copied()
    }

    /// Count visible items in the plans tree (phases + expanded features).
    fn plans_flat_count(&self, proj_idx: Option<usize>) -> usize {
        let Some(idx) = proj_idx else {
            return 0;
        };
        let Some(proj) = self.projects.get(idx) else {
            return 0;
        };
        let mut count = 0;
        for (i, phase) in proj.plan_phases.iter().enumerate() {
            count += 1;
            if self.plans_phase_expanded == i {
                count += phase.features.len();
            }
        }
        count
    }

    /// Map flat index to (is_phase_header, phase_idx, feature_idx).
    fn plans_item_at(
        &self,
        proj_idx: Option<usize>,
        flat_idx: usize,
    ) -> Option<(bool, usize, usize)> {
        let Some(idx) = proj_idx else {
            return None;
        };
        let Some(proj) = self.projects.get(idx) else {
            return None;
        };
        let mut pos = 0;
        for (i, phase) in proj.plan_phases.iter().enumerate() {
            if pos == flat_idx {
                return Some((true, i, 0));
            }
            pos += 1;
            if self.plans_phase_expanded == i {
                if flat_idx < pos + phase.features.len() {
                    return Some((false, i, flat_idx - pos));
                }
                pos += phase.features.len();
            }
        }
        None
    }

    /// Mark the selected feature as verified.
    fn plans_mark_verified(&mut self, proj_idx: Option<usize>) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some((false, phase_idx, feat_idx)) =
            self.plans_item_at(Some(idx), self.plans_tree_selected)
        {
            let resolved = self.projects.get(idx).and_then(|proj| {
                let plan_path = proj
                    .path
                    .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
                let feat = proj.plan_phases.get(phase_idx)?.features.get(feat_idx)?;
                Some((plan_path, feat.title.clone()))
            });
            if let Some((plan_path, title)) = resolved {
                let _ = orrch_core::mark_verified_in_plan(&plan_path, &title);
                self.plans_reload_project(Some(idx));
            }
        }
    }

    /// Cycle the selected feature's status forward or backward.
    fn plans_cycle_status(&mut self, proj_idx: Option<usize>, forward: bool) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some((false, phase_idx, feat_idx)) =
            self.plans_item_at(Some(idx), self.plans_tree_selected)
        {
            let resolved = self.projects.get(idx).and_then(|proj| {
                let plan_path = proj
                    .path
                    .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
                let feat = proj.plan_phases.get(phase_idx)?.features.get(feat_idx)?;
                let new_status = if forward {
                    feat.status.cycle_forward()
                } else {
                    feat.status.cycle_backward()
                };
                Some((plan_path, feat.title.clone(), new_status))
            });
            if let Some((plan_path, title, new_status)) = resolved {
                let _ = orrch_core::update_feature_status_in_plan(&plan_path, &title, new_status);
                self.plans_reload_project(Some(idx));
            }
        }
    }

    /// Set the selected feature to a specific status.
    fn plans_set_status(&mut self, proj_idx: Option<usize>, status: orrch_core::FeatureStatus) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some((false, phase_idx, feat_idx)) =
            self.plans_item_at(Some(idx), self.plans_tree_selected)
        {
            let resolved = self.projects.get(idx).and_then(|proj| {
                let plan_path = proj
                    .path
                    .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
                let feat = proj.plan_phases.get(phase_idx)?.features.get(feat_idx)?;
                Some((plan_path, feat.title.clone()))
            });
            if let Some((plan_path, title)) = resolved {
                let _ = orrch_core::update_feature_status_in_plan(&plan_path, &title, status);
                self.plans_reload_project(Some(idx));
            }
        }
    }

    /// Move the selected feature up or down.
    fn plans_move_feature(
        &mut self,
        proj_idx: Option<usize>,
        direction: orrch_core::MoveDirection,
    ) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some((false, phase_idx, feat_idx)) =
            self.plans_item_at(Some(idx), self.plans_tree_selected)
        {
            let plan_path = match self.projects.get(idx) {
                Some(proj) => proj
                    .path
                    .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md")),
                None => return,
            };
            if let Ok(true) =
                orrch_core::move_feature_in_plan(&plan_path, phase_idx, feat_idx, direction)
            {
                // Adjust selection to follow the moved feature
                match direction {
                    orrch_core::MoveDirection::Up => {
                        self.plans_tree_selected = self.plans_tree_selected.saturating_sub(1);
                    }
                    orrch_core::MoveDirection::Down => {
                        self.plans_tree_selected += 1;
                    }
                }
                self.plans_reload_project(Some(idx));
            }
        }
    }

    /// Open the project's PLAN.md in nvim.
    fn plans_edit_in_vim(&mut self, proj_idx: Option<usize>) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some(proj) = self.projects.get(idx) {
            let plan_path = proj
                .path
                .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
            if plan_path.exists() {
                let title = format!("[orrchestrator] Plan — {}", proj.name);
                self.vim_request = Some(VimRequest {
                    kind: VimKind::PlanFile,
                    file: plan_path,
                    title,
                });
            }
        }
    }

    /// Reload plan_phases for a specific project from disk.
    fn plans_reload_project(&mut self, proj_idx: Option<usize>) {
        let Some(idx) = proj_idx else {
            return;
        };
        if let Some(proj) = self.projects.get_mut(idx) {
            let plan_path = proj
                .path
                .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
            if let Ok(content) = std::fs::read_to_string(&plan_path) {
                proj.plan_phases = orrch_core::parse_plan(&content);
            }
        }
    }

    fn key_design_workforce(&mut self, key: KeyCode) -> Result<()> {
        // At content level: Left/Right switches workforce sub-tabs
        let items = self.wf_items_for_tab();
        let count = items.len();

        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Left => {
                self.workforce_tab = self.workforce_tab.prev();
                self.wf_selected = 0;
                self.wf_preview_scroll = 0;
            }
            KeyCode::Right => {
                self.workforce_tab = self.workforce_tab.next();
                self.wf_selected = 0;
                self.wf_preview_scroll = 0;
            }
            KeyCode::Up => {
                if self.wf_selected == 0 {
                    self.focus_depth = self.content_depth() - 1;
                } else {
                    self.wf_selected -= 1;
                    self.wf_preview_scroll = 0;
                }
            }
            KeyCode::Down => {
                if count > 0 && self.wf_selected < count - 1 {
                    self.wf_selected += 1;
                    self.wf_preview_scroll = 0;
                }
            }
            KeyCode::PageDown => {
                self.wf_preview_scroll += 10;
            }
            KeyCode::PageUp => {
                self.wf_preview_scroll = self.wf_preview_scroll.saturating_sub(10);
            }
            KeyCode::Home => {
                self.wf_selected = 0;
                self.wf_preview_scroll = 0;
            }
            KeyCode::End => {
                if count > 0 {
                    self.wf_selected = count - 1;
                }
                self.wf_preview_scroll = 0;
            }
            KeyCode::Char('n') => {
                // Harnesses: editor stub — edit files directly
                if self.workforce_tab == WorkforceTab::Harnesses {
                    self.notify(
                        "Harness editor coming soon — edit .md directly in library/harnesses/"
                            .into(),
                    );
                    return Ok(());
                }
                // New from template for current tab
                use orrch_library::templates::{TemplateCategory, create_from_template};
                let category = match self.workforce_tab {
                    WorkforceTab::Harnesses => unreachable!(),
                    WorkforceTab::Workflows => TemplateCategory::Workforce,
                    WorkforceTab::Teams => TemplateCategory::Operation,
                    WorkforceTab::Agents => TemplateCategory::Agent,
                    WorkforceTab::Skills => TemplateCategory::Skill,
                    WorkforceTab::Tools => TemplateCategory::Tool,
                    WorkforceTab::McpServers => TemplateCategory::McpServer,
                    WorkforceTab::Profiles => TemplateCategory::Agent, // reuse agent template for profiles
                    WorkforceTab::TrainingData | WorkforceTab::Models => {
                        self.notify("Coming soon".into());
                        return Ok(());
                    }
                };
                let orrch_dir = self.projects_dir.join("orrchestrator");
                match create_from_template(category, &orrch_dir) {
                    Ok(path) => {
                        let title = format!("[new {}]", self.workforce_tab.label());
                        self.vim_request = Some(VimRequest {
                            file: path,
                            kind: VimKind::NewIdea,
                            title,
                        });
                    }
                    Err(e) => self.notify(format!("Failed: {e}")),
                }
            }
            KeyCode::Char('N') => {
                // Task 31: AI-assisted creation.
                //
                // Same template path as `n`, but we prepend a prominent
                // "AI assistance" header comment to the freshly-created file
                // so the user can immediately describe what they want and
                // hand the file to a Claude session. This is the first slice
                // — a real "spawn Claude session with a creation-assistant
                // prompt" hook will replace the vim_request route in a
                // follow-up slice (the session harness dispatch lives
                // elsewhere and isn't wired yet).
                if self.workforce_tab == WorkforceTab::Harnesses {
                    self.notify("AI-assisted creation not available for Harnesses yet".into());
                    return Ok(());
                }
                use orrch_library::templates::{TemplateCategory, create_from_template};
                let category = match self.workforce_tab {
                    WorkforceTab::Harnesses => unreachable!(),
                    WorkforceTab::Workflows => TemplateCategory::Workforce,
                    WorkforceTab::Teams => TemplateCategory::Operation,
                    WorkforceTab::Agents => TemplateCategory::Agent,
                    WorkforceTab::Skills => TemplateCategory::Skill,
                    WorkforceTab::Tools => TemplateCategory::Tool,
                    WorkforceTab::McpServers => TemplateCategory::McpServer,
                    WorkforceTab::Profiles => TemplateCategory::Agent,
                    WorkforceTab::TrainingData | WorkforceTab::Models => {
                        self.notify("AI-assisted creation not available for this tab yet".into());
                        return Ok(());
                    }
                };
                let kind_label = self.workforce_tab.label();
                let orrch_dir = self.projects_dir.join("orrchestrator");
                match create_from_template(category, &orrch_dir) {
                    Ok(path) => {
                        // Prepend an AI-assistance header to the template
                        // body so the user sees it on open. We preserve the
                        // rest of the template file verbatim.
                        let ai_header = ai_assistance_header(kind_label);
                        if let Ok(existing) = std::fs::read_to_string(&path) {
                            let merged = format!("{ai_header}\n\n{existing}");
                            if let Err(e) = std::fs::write(&path, merged) {
                                self.notify(format!("Failed to seed AI header: {e}"));
                            }
                        }
                        let title = format!("[AI-assisted new {}]", kind_label);
                        self.vim_request = Some(VimRequest {
                            file: path,
                            kind: VimKind::NewIdea,
                            title,
                        });
                        self.notify(
                            "AI-assisted draft created. Edit the intent block at the top \
                             and submit the file to a Claude session to expand it."
                                .into(),
                        );
                    }
                    Err(e) => self.notify(format!("Failed: {e}")),
                }
            }
            KeyCode::Char('d') => {
                if self.workforce_tab == WorkforceTab::Harnesses {
                    self.notify(
                        "Harness editor coming soon — edit .md directly in library/harnesses/"
                            .into(),
                    );
                    return Ok(());
                }
                let items = self.wf_items_for_tab();
                if let Some((_, path)) = items.get(self.wf_selected) {
                    let p = path.clone();
                    let name = p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    if std::fs::remove_file(&p).is_ok() {
                        self.notify(format!("Deleted {name}"));
                        self.reload_all_library_data();
                    }
                }
            }
            KeyCode::Enter => {
                if self.workforce_tab == WorkforceTab::Harnesses {
                    self.notify(
                        "Harness editor coming soon — edit .md directly in library/harnesses/"
                            .into(),
                    );
                    return Ok(());
                }
                let items = self.wf_items_for_tab();
                if let Some((_, path)) = items.get(self.wf_selected) {
                    let p = path.clone();
                    let title = format!(
                        "[{}] {}",
                        self.workforce_tab.label(),
                        p.file_name().unwrap_or_default().to_string_lossy()
                    );
                    self.vim_request = Some(VimRequest {
                        file: p,
                        kind: VimKind::NewIdea,
                        title,
                    });
                }
            }
            // 94a / OPT-014: inline rename for the selected workforce file (r or F2)
            KeyCode::Char('r') | KeyCode::F(2) => {
                let items = self.wf_items_for_tab();
                if let Some((name, _)) = items.get(self.wf_selected) {
                    // Strip .md extension for editing comfort; we re-append on save
                    self.rename_buffer = name.trim_end_matches(".md").to_string();
                    let idx = self.wf_selected;
                    self.sub = SubView::RenameWorkforce(idx);
                }
            }
            // INS-004: force re-scan all library/workforce data from disk (now uppercase R)
            KeyCode::Char('R') => {
                self.reload_all_library_data();
                self.wf_selected = self
                    .wf_selected
                    .min(self.wf_items_for_tab().len().saturating_sub(1));
                self.notify("Refreshed all workforce/library data from disk".into());
            }
            // Task 3: export currently selected workforce to ~/Downloads/<name>.md
            KeyCode::Char('x') if self.workforce_tab == WorkforceTab::Workflows => {
                let items = self.wf_items_for_tab();
                let Some((name, path)) = items.get(self.wf_selected).cloned() else {
                    self.notify("No workforce selected".into());
                    return Ok(());
                };
                // Parse the selected file into a Workforce (round-trip for clean serialization)
                match orrch_workforce::engine::import_workforce_from_path(&path) {
                    Ok(wf) => {
                        // Sanitize name: spaces -> _, keep alnum/dash/underscore
                        let sanitized: String = name
                            .chars()
                            .map(|c| if c == ' ' { '_' } else { c })
                            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                            .collect();
                        let filename = if sanitized.is_empty() {
                            "workforce".to_string()
                        } else {
                            sanitized
                        };
                        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
                        let out_path = PathBuf::from(home)
                            .join("Downloads")
                            .join(format!("{filename}.md"));
                        // Ensure parent dir exists
                        if let Some(parent) = out_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        match orrch_workforce::engine::export_workforce_to_path(&wf, &out_path) {
                            Ok(()) => self.notify(format!("Exported to {}", out_path.display())),
                            Err(e) => self.notify(format!("Export failed: {e}")),
                        }
                    }
                    Err(e) => self.notify(format!("Export failed: {e}")),
                }
            }
            // Task 3: import workforce from ~/Downloads/import.md into the in-memory list
            KeyCode::Char('i') if self.workforce_tab == WorkforceTab::Workflows => {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
                let in_path = PathBuf::from(home).join("Downloads").join("import.md");
                match orrch_workforce::engine::import_workforce_from_path(&in_path) {
                    Ok(wf) => {
                        let wf_name = wf.name.clone();
                        // Add to in-memory lists so it renders in the Workflows tab.
                        // workforce_files drives the tab list; loaded_workforces is the parsed cache.
                        self.workforce_files
                            .push((wf_name.clone(), in_path.clone()));
                        self.workforce_files.sort_by(|a, b| a.0.cmp(&b.0));
                        self.loaded_workforces.push(wf);
                        self.notify(format!("Imported {wf_name}"));
                    }
                    Err(e) => self.notify(format!("Import failed: {e}")),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Get the list of (name, path) items for the current workforce tab.
    pub fn wf_items_for_tab(&self) -> Vec<(String, PathBuf)> {
        match self.workforce_tab {
            WorkforceTab::Harnesses => self
                .library_harnesses
                .iter()
                .map(|h| (h.name.clone(), h.path.clone()))
                .collect(),
            WorkforceTab::Workflows => self.workforce_files.clone(),
            WorkforceTab::Teams => self.operation_files.clone(),
            WorkforceTab::Agents => self
                .agent_profiles
                .iter()
                .map(|a| (a.name.clone(), a.path.clone()))
                .collect(),
            WorkforceTab::Skills => self.library_skills.clone(),
            WorkforceTab::Tools => self.library_tools.clone(),
            WorkforceTab::McpServers => self
                .library_mcp_servers
                .iter()
                .map(|s| (s.name.clone(), s.path.clone()))
                .collect(),
            WorkforceTab::Profiles => self.library_profiles.clone(),
            WorkforceTab::TrainingData | WorkforceTab::Models => Vec::new(),
        }
    }

    /// Reload all library/workforce data from disk.
    fn reload_all_library_data(&mut self) {
        let orrch_dir = self.projects_dir.join("orrchestrator");
        let library_root = orrch_dir.join("library");
        self.agent_profiles = load_agents(&agents_dir());
        self.library_models = orrch_library::load_models(&library_root.join("models"));
        self.library_harnesses = orrch_library::load_harnesses(&library_root.join("harnesses"));
        self.library_mcp_servers = orrch_library::load_all_mcp_servers(
            &library_root.join("mcp_servers"),
            Some(&orrch_dir),
        );
        self.library_skills = scan_skills_dir_filtered(&library_root.join("skills"));
        self.library_tools = scan_md_dir(&library_root.join("tools"));
        self.library_profiles = scan_md_dir(&library_root.join("profiles"));
        self.library_pi_extensions =
            orrch_library::load_pi_extensions(&library_root.join("pi-extensions"));
        self.workforce_files = scan_md_dir(&orrch_dir.join("workforces"));
        self.operation_files = scan_md_dir(&orrch_dir.join("operations"));
    }

    fn key_library(&mut self, key: KeyCode) -> Result<()> {
        // Library is a read-only browser within Design. Left/Right switches sub-tabs at content level.
        // Valve controls (v/V) and MCP toggle (e) are operational, not content editing.
        let count = self.library_item_count();
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Left => {
                self.library_sub = self.library_sub.prev();
                self.library_selected = 0;
                self.library_preview_scroll = 0;
            }
            KeyCode::Right => {
                self.library_sub = self.library_sub.next();
                self.library_selected = 0;
                self.library_preview_scroll = 0;
            }
            KeyCode::Up if self.library_sub == LibrarySub::Fit => {
                if self.fit_row == 0 {
                    self.focus_depth = self.content_depth() - 1;
                } else {
                    self.fit_row -= 1;
                }
            }
            KeyCode::Down if self.library_sub == LibrarySub::Fit => {
                if !self.fit_results.is_empty() && self.fit_row < self.fit_results.len() - 1 {
                    self.fit_row += 1;
                }
            }
            KeyCode::Up => {
                if self.library_selected == 0 {
                    self.focus_depth = self.content_depth() - 1;
                } else {
                    self.library_selected -= 1;
                    self.library_preview_scroll = 0;
                }
            }
            KeyCode::Down => {
                if count > 0 && self.library_selected < count - 1 {
                    self.library_selected += 1;
                    self.library_preview_scroll = 0;
                }
            }
            KeyCode::PageDown => {
                self.library_preview_scroll += 10;
            }
            KeyCode::PageUp => {
                self.library_preview_scroll = self.library_preview_scroll.saturating_sub(10);
            }
            KeyCode::Home => {
                self.library_selected = 0;
                self.library_preview_scroll = 0;
            }
            KeyCode::End => {
                if count > 0 {
                    self.library_selected = count - 1;
                }
                self.library_preview_scroll = 0;
            }
            KeyCode::Char('v') if self.library_sub == LibrarySub::Models => {
                if let Some(model) = self.library_models.get(self.library_selected) {
                    let provider = model.provider.clone();
                    if self.valve_store.is_blocked(&provider) {
                        self.valve_store.open(&provider);
                        self.notify(format!("Valve OPENED: {}", provider));
                    } else {
                        self.valve_store.close(&provider, "manual shutoff", None);
                        self.notify(format!("Valve CLOSED: {}", provider));
                    }
                }
            }
            KeyCode::Char('V') if self.library_sub == LibrarySub::Models => {
                if let Some(model) = self.library_models.get(self.library_selected) {
                    let provider = model.provider.clone();
                    // Close until next Friday at 00:00 UTC (billing cycle reset)
                    self.valve_store.close_until_next_weekday(&provider, 5, 0); // 5 = Friday
                    let valve = self.valve_store.valves.get(&provider);
                    let display = valve
                        .map(|v| v.reopen_display())
                        .unwrap_or_else(|| "?".into());
                    self.notify(format!("Valve CLOSED: {} — reopens {}", provider, display));
                }
            }
            KeyCode::Char('e') if self.library_sub == LibrarySub::McpServers => {
                let idx = self.library_selected;
                if idx < self.library_mcp_servers.len() {
                    self.library_mcp_servers[idx].enabled = !self.library_mcp_servers[idx].enabled;
                    let name = self.library_mcp_servers[idx].name.clone();
                    let status = if self.library_mcp_servers[idx].enabled {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    self.notify(format!("{} {}", name, status));
                }
            }
            KeyCode::Char('n') if self.library_sub == LibrarySub::Connections => {
                self.start_new_connection();
            }
            KeyCode::Char('e') if self.library_sub == LibrarySub::Connections => {
                self.start_edit_connection();
            }
            KeyCode::Char('d') if self.library_sub == LibrarySub::Connections => {
                if self
                    .connection_store
                    .list()
                    .get(self.library_selected)
                    .is_some()
                {
                    self.sub = SubView::ConfirmDeleteConnection;
                }
            }
            KeyCode::Char('v') if self.library_sub == LibrarySub::Connections => {
                self.toggle_selected_connection();
            }
            KeyCode::Char('t') if self.library_sub == LibrarySub::Connections => {
                self.test_selected_connection();
            }
            // Task 28: Pull library repo from git remote.
            KeyCode::Char('P') => {
                let dir = self.library_dir.clone();
                if !dir.join(".git").exists() {
                    self.notify(format!("Library pull: not a git repo ({})", dir.display()));
                } else {
                    match orrch_library::sync_pull(&dir) {
                        Ok(()) => self.notify("Library pulled".into()),
                        Err(e) => self.notify(format!("Library pull failed: {}", e)),
                    }
                }
            }
            // Task 28: Push library repo to git remote.
            KeyCode::Char('U') => {
                let dir = self.library_dir.clone();
                if !dir.join(".git").exists() {
                    self.notify(format!("Library push: not a git repo ({})", dir.display()));
                } else {
                    match orrch_library::sync_push(&dir, "chore(library): sync") {
                        Ok(()) => self.notify("Library pushed".into()),
                        Err(e) => self.notify(format!("Library push failed: {}", e)),
                    }
                }
            }
            // INS-004: force re-scan library data from disk
            KeyCode::Char('r') => {
                self.reload_library();
                self.notify("Refreshed library data from disk".into());
            }
            // Task 62: Register new external MCP server
            KeyCode::Char('n') if self.library_sub == LibrarySub::McpServers => {
                self.add_mcp_name.clear();
                self.add_mcp_desc.clear();
                self.add_mcp_transport = 0;
                self.add_mcp_command.clear();
                self.add_mcp_args.clear();
                self.add_mcp_roles.clear();
                self.add_mcp_field = 0;
                self.sub = SubView::AddMcpServer;
            }
            // PI-003: create new PI extension from template
            KeyCode::Char('n') if self.library_sub == LibrarySub::PiExtensions => {
                use orrch_library::templates::{TemplateCategory, create_from_template};
                let orrch_dir = self.projects_dir.join("orrchestrator");
                match create_from_template(TemplateCategory::PiExtension, &orrch_dir) {
                    Ok(path) => {
                        let title = format!(
                            "[new PI extension] {}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        );
                        self.vim_request = Some(VimRequest {
                            file: path,
                            kind: VimKind::NewIdea,
                            title,
                        });
                        self.reload_library();
                    }
                    Err(e) => self.notify(format!("Failed to create PI extension: {e}")),
                }
            }
            // PI-003: edit selected PI extension
            KeyCode::Char('e') if self.library_sub == LibrarySub::PiExtensions => {
                if let Some(item) = self.library_pi_extensions.get(self.library_selected) {
                    let path = item.path.clone();
                    let title = format!(
                        "[PI ext] {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    self.vim_request = Some(VimRequest {
                        file: path,
                        kind: VimKind::NewIdea,
                        title,
                    });
                }
            }
            // PI-003: export selected skill as PI extension
            KeyCode::Char('x') if self.library_sub == LibrarySub::Skills => {
                if let Some((_, skill_path)) = self.library_skills.get(self.library_selected) {
                    let pi_ext_dir = self
                        .projects_dir
                        .join("orrchestrator")
                        .join("library")
                        .join("pi-extensions");
                    let skill_path = skill_path.clone();
                    match orrch_library::translate_skill_to_pi_extension(&skill_path, &pi_ext_dir) {
                        Ok(out) => {
                            let name = out
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            self.notify(format!("Exported to pi-extensions/{name}"));
                            self.library_pi_extensions =
                                orrch_library::load_pi_extensions(&pi_ext_dir);
                        }
                        Err(e) => self.notify(format!("Export failed: {e}")),
                    }
                }
            }
            // PI-003: export selected tool as PI extension
            KeyCode::Char('x') if self.library_sub == LibrarySub::Tools => {
                if let Some((_, tool_path)) = self.library_tools.get(self.library_selected) {
                    let pi_ext_dir = self
                        .projects_dir
                        .join("orrchestrator")
                        .join("library")
                        .join("pi-extensions");
                    let tool_path = tool_path.clone();
                    match orrch_library::translate_tool_to_pi_extension(&tool_path, &pi_ext_dir) {
                        Ok(out) => {
                            let name = out
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            self.notify(format!("Exported to pi-extensions/{name}"));
                            self.library_pi_extensions =
                                orrch_library::load_pi_extensions(&pi_ext_dir);
                        }
                        Err(e) => self.notify(format!("Export failed: {e}")),
                    }
                }
            }
            // HWF-005: cycle selected machine (localhost + registry)
            KeyCode::Char('m') if self.library_sub == LibrarySub::Fit => {
                let n = self.fit_registry.all().len();
                if n > 0 {
                    self.fit_machine_idx = (self.fit_machine_idx + 1) % n;
                    self.fit_row = 0;
                    self.fit_probed_machine = None; // force lazy re-probe (cached, fast)
                }
            }
            KeyCode::Char('M') if self.library_sub == LibrarySub::Fit => {
                let n = self.fit_registry.all().len();
                if n > 0 {
                    self.fit_machine_idx = (self.fit_machine_idx + n - 1) % n;
                    self.fit_row = 0;
                    self.fit_probed_machine = None;
                }
            }
            // HWF-005: force re-scan (bypass 30-min probe cache)
            KeyCode::Char('R') if self.library_sub == LibrarySub::Fit => {
                self.refresh_fit(true);
            }
            _ => {}
        }
        Ok(())
    }

    fn selected_connection(&self) -> Option<&orrch_core::Connection> {
        self.connection_store.list().get(self.library_selected)
    }

    fn start_new_connection(&mut self) {
        self.connection_preset_idx = 0;
        self.connection_form = self
            .connection_presets
            .first()
            .cloned()
            .unwrap_or_else(blank_connection_form);
        self.connection_edit_original = None;
        self.connection_form_error = None;
        self.sub = SubView::ConnectionPreset;
    }

    fn start_edit_connection(&mut self) {
        let Some(connection) = self.selected_connection().cloned() else {
            self.notify("No connection selected".into());
            return;
        };
        self.connection_form = connection.clone();
        self.connection_edit_original = Some(connection.name);
        self.connection_form_error = None;
        self.sub = SubView::ConnectionName;
    }

    fn toggle_selected_connection(&mut self) {
        let Some((name, enabled)) = self
            .selected_connection()
            .map(|c| (c.name.clone(), !c.enabled))
        else {
            self.notify("No connection selected".into());
            return;
        };
        match self
            .connection_store
            .set_enabled(&name, enabled)
            .and_then(|_| self.connection_store.save())
        {
            Ok(()) => self.notify(format!(
                "{name} {}",
                if enabled { "enabled" } else { "disabled" }
            )),
            Err(err) => self.notify(format!("Connection save failed: {err}")),
        }
    }

    fn test_selected_connection(&mut self) {
        let Some(connection) = self.selected_connection().cloned() else {
            self.notify("No connection selected".into());
            return;
        };
        let name = connection.name.clone();
        self.connection_test_status
            .insert(name.clone(), "testing...".to_string());
        let tx = self.connection_test_tx.clone();
        std::thread::Builder::new()
            .name(format!("orrch-connection-test-{name}"))
            .spawn(move || {
                let status = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => match rt.block_on(orrch_core::test_connection(&connection)) {
                        Ok(message) => message,
                        Err(err) => {
                            sanitize_connection_status(&connection, &format!("failed: {err}"))
                        }
                    },
                    Err(err) => format!("failed: runtime unavailable: {err}"),
                };
                let _ = tx.send((name, status));
            })
            .ok();
    }

    fn key_connection_preset(&mut self, key: KeyCode) -> Result<()> {
        let total = self.connection_presets.len() + 1;
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Up => {
                self.connection_preset_idx = if self.connection_preset_idx == 0 {
                    total - 1
                } else {
                    self.connection_preset_idx - 1
                }
            }
            KeyCode::Down | KeyCode::Tab => {
                self.connection_preset_idx = (self.connection_preset_idx + 1) % total
            }
            KeyCode::Enter => {
                self.connection_form = self
                    .connection_presets
                    .get(self.connection_preset_idx)
                    .cloned()
                    .unwrap_or_else(blank_connection_form);
                self.connection_form_error = None;
                self.sub = SubView::ConnectionName;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_name(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = if self.connection_edit_original.is_some() {
                    SubView::List
                } else {
                    SubView::ConnectionPreset
                }
            }
            KeyCode::Enter => {
                let name = self.connection_form.name.trim().to_string();
                if name.is_empty() {
                    self.connection_form_error = Some("Name cannot be empty".into());
                    return Ok(());
                }
                if name.contains(|ch: char| ch.is_whitespace() || "/\\:$".contains(ch)) {
                    self.connection_form_error =
                        Some("Use a simple name without spaces or path characters".into());
                    return Ok(());
                }
                self.connection_form.name = name;
                self.connection_form_error = None;
                self.sub = SubView::ConnectionBaseUrl;
            }
            KeyCode::Backspace => {
                self.connection_form.name.pop();
                self.connection_form_error = None;
            }
            KeyCode::Char(c) => {
                self.connection_form.name.push(c);
                self.connection_form_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_base_url(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::ConnectionName,
            KeyCode::Enter => {
                let base_url = self
                    .connection_form
                    .base_url
                    .trim()
                    .trim_end_matches('/')
                    .to_string();
                if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
                    self.connection_form_error =
                        Some("Base URL must start with http:// or https://".into());
                    return Ok(());
                }
                self.connection_form.base_url = base_url;
                self.connection_form_error = None;
                self.sub = SubView::ConnectionApiKey;
            }
            KeyCode::Backspace => {
                self.connection_form.base_url.pop();
                self.connection_form_error = None;
            }
            KeyCode::Char(c) => {
                self.connection_form.base_url.push(c);
                self.connection_form_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_api_key(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::ConnectionBaseUrl,
            KeyCode::Enter => {
                self.connection_form_error = None;
                self.sub = SubView::ConnectionModel;
            }
            KeyCode::Backspace => {
                self.connection_form.api_key.pop();
                self.connection_form_error = None;
            }
            KeyCode::Char(c) => {
                self.connection_form.api_key.push(c);
                self.connection_form_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_model(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::ConnectionApiKey,
            KeyCode::Enter => {
                let model = self.connection_form.default_model.trim().to_string();
                if model.is_empty() {
                    self.connection_form_error = Some("Default model cannot be empty".into());
                    return Ok(());
                }
                self.connection_form.default_model = model;
                self.connection_form_error = None;
                self.sub = SubView::ConnectionRateLimit;
            }
            KeyCode::Backspace => {
                self.connection_form.default_model.pop();
                self.connection_form_error = None;
            }
            KeyCode::Char(c) => {
                self.connection_form.default_model.push(c);
                self.connection_form_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_rate_limit(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::ConnectionModel,
            KeyCode::Enter => {
                self.connection_form_error = None;
                self.sub = SubView::ConnectionConfirm;
            }
            KeyCode::Backspace => {
                let mut value = self.connection_form.rate_limit_rpm.to_string();
                value.pop();
                self.connection_form.rate_limit_rpm = value.parse::<u32>().unwrap_or(0);
                self.connection_form_error = None;
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let mut value = self.connection_form.rate_limit_rpm.to_string();
                if self.connection_form.rate_limit_rpm == 0 {
                    value.clear();
                }
                value.push(c);
                self.connection_form.rate_limit_rpm = value.parse::<u32>().unwrap_or(0);
                self.connection_form_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_connection_confirm(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::ConnectionRateLimit,
            KeyCode::Char('y') | KeyCode::Enter => {
                let connection = self.connection_form.clone();
                let result = if let Some(original) = self.connection_edit_original.clone() {
                    self.connection_store.update(&original, connection)
                } else {
                    self.connection_store.add(connection)
                };
                match result.and_then(|_| self.connection_store.save()) {
                    Ok(()) => {
                        self.library_selected = self
                            .connection_store
                            .list()
                            .iter()
                            .position(|c| c.name == self.connection_form.name)
                            .unwrap_or(0);
                        self.notify(format!("Connection saved: {}", self.connection_form.name));
                        self.sub = SubView::List;
                    }
                    Err(err) => self.connection_form_error = Some(format!("Failed: {err}")),
                }
            }
            KeyCode::Char('n') => self.sub = SubView::ConnectionName,
            _ => {}
        }
        Ok(())
    }

    fn key_confirm_delete_connection(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc | KeyCode::Char('n') => self.sub = SubView::List,
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some(name) = self
                    .selected_connection()
                    .map(|connection| connection.name.clone())
                {
                    self.connection_store.remove(&name);
                    self.connection_test_status.remove(&name);
                    match self.connection_store.save() {
                        Ok(()) => self.notify(format!("Deleted connection: {name}")),
                        Err(err) => self.notify(format!("Connection save failed: {err}")),
                    }
                    self.library_selected = self
                        .library_selected
                        .min(self.connection_store.list().len().saturating_sub(1));
                }
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }

    /// Task 28: clone the configured library repo into `library_dir` if it's
    /// not already a git repo. No-op when `library_repo_url` is `None`.
    /// Failures are logged via `tracing::warn!` and do not abort startup.
    pub fn library_clone_if_missing(&self) {
        let Some(url) = self.library_repo_url.as_ref() else {
            return;
        };
        if self.library_dir.join(".git").exists() {
            return;
        }
        if let Err(e) = orrch_library::clone_if_missing(&self.library_dir, url) {
            tracing::warn!("library clone_if_missing failed: {}", e);
        }
    }

    /// HWF-005: probe the selected machine (cached unless `fresh`) and re-rank.
    /// Lazy: callers invoke from the draw path when fit_probed_machine != current
    /// machine name, and from the 'R' handler with fresh=true.
    pub(crate) fn refresh_fit(&mut self, fresh: bool) {
        let machines = self.fit_registry.all();
        if let Some(m) = machines.get(self.fit_machine_idx) {
            let opts = orrch_hwfit::RankOptions {
                limit: 50,
                sort: "score",
                ..Default::default()
            };
            let (system, results) = orrch_hwfit::rank_for_machine(m, fresh, &opts);
            self.fit_system = Some(system);
            self.fit_results = results;
            self.fit_row = self.fit_row.min(self.fit_results.len().saturating_sub(1));
            self.fit_probed_machine = Some(m.name.clone());
        }
    }

    /// Reload all library data from disk (after create/delete/edit).
    fn reload_library(&mut self) {
        self.reload_all_library_data();
        let count = self.library_item_count();
        self.library_selected = self.library_selected.min(count.saturating_sub(1));
    }

    fn library_item_count(&self) -> usize {
        match self.library_sub {
            LibrarySub::Fit => self.fit_results.len(),
            LibrarySub::Agents => self.agent_profiles.len(),
            LibrarySub::Models => self.library_models.len(),
            LibrarySub::Harnesses => self.library_harnesses.len(),
            LibrarySub::McpServers => self.library_mcp_servers.len(),
            LibrarySub::Skills => self.library_skills.len(),
            LibrarySub::Tools => self.library_tools.len(),
            LibrarySub::Connections => self.connection_store.list().len(),
            LibrarySub::PiExtensions => self.library_pi_extensions.len(),
        }
    }

    fn key_placeholder(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up => {
                self.focus_depth = 0;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_voice_tab(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char(' ') | KeyCode::Char('t') => {
                let _ = orrch_voice::request_voice_toggle();
                Ok(())
            }
            _ => self.key_placeholder(key),
        }
    }

    /// Key handler for the Hypervise > Loops sub-tab (overhaul point 8).
    /// Minimal: arrow keys navigate the loop list; `t` toggles enabled;
    /// `Del` removes the selected loop; `r` reloads from disk.
    fn key_hypervise_loops(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up => {
                if self.loop_selected > 0 {
                    self.loop_selected -= 1;
                } else {
                    self.focus_depth = 0;
                }
            }
            KeyCode::Down => {
                if self.loop_selected + 1 < self.loop_schedules.len() {
                    self.loop_selected += 1;
                }
            }
            KeyCode::Char('r') => {
                self.loop_schedules = orrch_core::load_loops(&self.projects_dir);
                if self.loop_selected >= self.loop_schedules.len() {
                    self.loop_selected = self.loop_schedules.len().saturating_sub(1);
                }
            }
            KeyCode::Char('t') => {
                if let Some(s) = self.loop_schedules.get(self.loop_selected) {
                    let id = s.id.clone();
                    let _ = orrch_core::toggle_loop(&self.projects_dir, &id);
                    self.loop_schedules = orrch_core::load_loops(&self.projects_dir);
                }
            }
            KeyCode::Delete => {
                if let Some(s) = self.loop_schedules.get(self.loop_selected) {
                    let id = s.id.clone();
                    let _ = orrch_core::delete_loop(&self.projects_dir, &id);
                    self.loop_schedules = orrch_core::load_loops(&self.projects_dir);
                    if self.loop_selected >= self.loop_schedules.len() {
                        self.loop_selected = self.loop_schedules.len().saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Key handler for the Publish panel (item 98).
    fn key_publish(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Left => {
                self.publish_tab = self.publish_tab.prev();
                self.refresh_publish_tab();
            }
            KeyCode::Right => {
                self.publish_tab = self.publish_tab.next();
                self.refresh_publish_tab();
            }
            KeyCode::Char('r') => {
                self.refresh_publish_tab();
            }
            KeyCode::Char('v') => {
                // Preview next patch version changelog (does NOT create tag)
                if self.publish_tab == PublishTab::Packaging {
                    let proj_dir = self.projects_dir.join("orrchestrator");
                    if proj_dir.exists() {
                        let version = orrch_core::release::next_version_string(
                            &proj_dir,
                            orrch_core::release::BumpKind::Patch,
                        );
                        let entry =
                            orrch_core::release::generate_changelog_entry(&proj_dir, &version);
                        self.release_notes_preview =
                            Some(format!("Preview: {version} (not yet tagged)\n\n{entry}"));
                    }
                }
            }
            KeyCode::Char('b') => {
                // Trigger synchronous build of all detected targets
                if self.publish_tab == PublishTab::Packaging && !self.build_running {
                    let proj_dir = self.projects_dir.join("orrchestrator");
                    if proj_dir.exists() {
                        if self.build_targets.is_empty() {
                            self.build_targets =
                                orrch_core::release::detect_build_targets(&proj_dir);
                        }
                        self.build_running = true;
                        self.build_results = self
                            .build_targets
                            .iter()
                            .map(|t| orrch_core::release::build_artifact(&proj_dir, t))
                            .collect();
                        self.build_running = false;
                    }
                }
            }
            KeyCode::Char('j') | KeyCode::Down => match self.publish_tab {
                PublishTab::Distribution => {
                    if let Some(ref s) = self.distribution_status {
                        let len = s.len();
                        if len > 0 {
                            self.distribution_selected =
                                (self.distribution_selected + 1).min(len - 1);
                        }
                    }
                }
                PublishTab::History => {
                    if let Some(ref h) = self.release_history {
                        let len = h.len();
                        if len > 0 {
                            self.history_selected = (self.history_selected + 1).min(len - 1);
                        }
                    }
                }
                PublishTab::Marketing => {
                    self.marketing_scroll = self.marketing_scroll.saturating_add(1);
                }
                PublishTab::Brands => {
                    let len = self.brand_profiles.len();
                    if len > 0 {
                        self.brand_selected = (self.brand_selected + 1).min(len - 1);
                    }
                }
                _ => {}
            },
            KeyCode::Char('k') => match self.publish_tab {
                PublishTab::Distribution => {
                    self.distribution_selected = self.distribution_selected.saturating_sub(1);
                }
                PublishTab::History => {
                    self.history_selected = self.history_selected.saturating_sub(1);
                }
                PublishTab::Marketing => {
                    self.marketing_scroll = self.marketing_scroll.saturating_sub(1);
                }
                PublishTab::Brands => {
                    self.brand_selected = self.brand_selected.saturating_sub(1);
                }
                _ => {}
            },
            KeyCode::Char('D') => {
                // 108: Rollback — delete the selected tag (Packaging tab uses
                // the most-recent tag from history; History tab uses the
                // currently selected row).
                let tag_opt: Option<String> = match self.publish_tab {
                    PublishTab::Packaging => {
                        let dir = self.projects_dir.join("orrchestrator");
                        let history = orrch_core::release::load_release_history(&dir);
                        history.into_iter().next().map(|e| e.tag)
                    }
                    PublishTab::History => self
                        .release_history
                        .as_ref()
                        .and_then(|h| h.get(self.history_selected))
                        .map(|e| e.tag.clone()),
                    _ => None,
                };
                if let Some(tag) = tag_opt {
                    self.rename_buffer = tag; // reuse buffer to pass tag through confirm
                    self.sub = SubView::ConfirmRollback;
                } else {
                    self.notify("No release tag selected".into());
                }
            }
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up => {
                self.focus_depth = 0;
            }
            _ => {}
        }
        Ok(())
    }

    /// Refresh data for the currently active Publish tab.
    pub fn refresh_publish_tab(&mut self) {
        match self.publish_tab {
            PublishTab::Packaging => self.refresh_packaging_data(),
            PublishTab::Compliance => self.refresh_compliance_data(),
            PublishTab::Brands => {
                let dir = self.projects_dir.join("orrchestrator").join("brands");
                self.brand_profiles = scan_md_dir(&dir);
                if self.brand_selected >= self.brand_profiles.len() {
                    self.brand_selected = self.brand_profiles.len().saturating_sub(1);
                }
            }
            PublishTab::Distribution => {
                let dir = self.projects_dir.join("orrchestrator");
                if dir.exists() {
                    self.distribution_status =
                        Some(orrch_core::release::detect_distribution_status(&dir));
                }
            }
            PublishTab::History => {
                let dir = self.projects_dir.join("orrchestrator");
                if dir.exists() {
                    self.release_history = Some(orrch_core::release::load_release_history(&dir));
                }
            }
            PublishTab::Marketing => {
                let dir = self.projects_dir.join("orrchestrator");
                if dir.exists() {
                    self.marketing_metadata =
                        Some(orrch_core::release::load_marketing_metadata(&dir));
                }
            }
        }
    }

    /// Regenerate release notes, checklist, and detect build targets for the Packaging tab.
    pub fn refresh_packaging_data(&mut self) {
        let proj_dir = self.projects_dir.join("orrchestrator");
        // 108: clear rollback advisory on refresh
        self.rollback_advisory = None;
        if proj_dir.exists() {
            self.release_notes_preview =
                Some(orrch_core::release::generate_release_notes(&proj_dir));
            self.checklist_results = orrch_core::release::run_checklist(&proj_dir)
                .into_iter()
                .map(|(check, passed)| (check.label().to_string(), passed))
                .collect();
            if self.build_targets.is_empty() {
                self.build_targets = orrch_core::release::detect_build_targets(&proj_dir);
            }
        }
    }

    /// Refresh license + copyright data for the Compliance tab.
    pub fn refresh_compliance_data(&mut self) {
        let proj_dir = self.projects_dir.join("orrchestrator");
        if proj_dir.exists() {
            self.license_report = Some(orrch_core::compliance::scan_licenses(&proj_dir));
            self.copyright_report = Some(orrch_core::compliance::check_copyright(&proj_dir));
        }
    }

    fn key_ideas(&mut self, key: KeyCode) -> Result<()> {
        // Intake review mode takes over the Intentions panel
        if self.intake_review.is_some() {
            return self.key_intake_review(key);
        }
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('n') => {
                self.request_vim(VimKind::NewIdea);
            }
            KeyCode::Enter => {
                // Open selected idea in nvim for editing
                if let Some(idea) = self.ideas.get(self.idea_selected) {
                    let path = idea.path.clone();
                    let title = format!("[intentions] {}", idea.title);
                    self.vim_request = Some(VimRequest {
                        file: path,
                        kind: VimKind::NewIdea,
                        title,
                    });
                }
            }
            KeyCode::Char('s') => {
                // Submit selected idea to instruction intake pipeline.
                //
                // Each submission gets its own per-idea workspace under
                // plans/.pipeline/<stem>/ so concurrent submissions cannot
                // clobber each other's workflow.json or review.json.
                if let Some(idea) = self.ideas.get(self.idea_selected) {
                    if idea.pipeline.is_submitted() {
                        self.notify(format!("Already submitted ({}%)", idea.pipeline.progress));
                    } else {
                        // Layer 2: ask any orrch-spawned nvim listening on
                        // the per-file socket to flush its buffer to disk.
                        let saved = orrch_core::vault::request_nvim_save(&idea.path);

                        // Layer 1: if Layer 2 didn't take (no socket, or
                        // user opened nvim outside orrch), refuse to submit
                        // when a live editor still holds a swap file. This
                        // prevents the silent stale-disk submission bug.
                        if !saved
                            && let Some((_swap, pid)) =
                                orrch_core::vault::detect_live_editor_for(&idea.path)
                        {
                            self.notify(format!(
                                    "Submit blocked: nvim (pid {pid}) has '{}' open with possibly-unsaved edits. Save (:w) and retry.",
                                    idea.filename
                                ));
                            return Ok(());
                        }

                        let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                        let idea_path = idea.path.clone();
                        let idea_filename = idea.filename.clone();
                        let idea_title = idea.title.clone();
                        match orrch_core::vault::submit_to_pipeline(&vault, idea) {
                            Ok(_) => {
                                // Pre-create the per-idea workspace so the
                                // skill doesn't have to mkdir on first write.
                                let workspace =
                                    orrch_core::vault::intake_workspace(&vault, &idea_filename);
                                let _ = std::fs::create_dir_all(&workspace);

                                let project_dir = self.projects_dir.join("orrchestrator");
                                let goal = format!(
                                    "Call the instruction_intake tool with arguments file_path={}, workspace={}, source_idea={}",
                                    idea_path.display(),
                                    workspace.display(),
                                    idea_filename,
                                );
                                // Unique session name keyed on the idea
                                // stem so concurrent submissions don't kill
                                // each other (spawn_in_category kills any
                                // existing window with the same name).
                                let stem = idea_filename.trim_end_matches(".md");
                                let session_name = format!("intake-{stem}");
                                let _ = self.spawn_session_named(
                                    &project_dir,
                                    BackendKind::Claude,
                                    Some(&goal),
                                    Some(&session_name),
                                );
                                self.notify(format!("Pipeline started: {}", idea_title));
                                self.ideas = orrch_core::vault::load_ideas(&vault);
                            }
                            Err(e) => self.notify(format!("Submit failed: {e}")),
                        }
                    }
                }
            }
            // 94b / OPT-014: inline rename for the selected idea file (r or F2 = rename, R = review)
            KeyCode::Char('r') | KeyCode::F(2) => {
                if let Some(idea) = self.ideas.get(self.idea_selected) {
                    self.rename_buffer = idea.title.clone();
                    let idx = self.idea_selected;
                    self.sub = SubView::RenameIdea(idx);
                }
            }
            KeyCode::Char('R') => {
                // Review selected idea — show raw idea (left) vs its derived
                // instructions (right). Prefer the per-idea workspace's
                // review.json (which has the actual COO output) and fall
                // back to scanning the project inbox if no review exists.
                if let Some(idea) = self.ideas.get(self.idea_selected) {
                    let raw = std::fs::read_to_string(&idea.path).unwrap_or_default();
                    let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                    let workspace = orrch_core::vault::intake_workspace(&vault, &idea.filename);
                    let review_path = workspace.join("review.json");

                    if review_path.exists()
                        && let Some(loaded) = orrch_core::load_review_at(&workspace)
                    {
                        self.intake_review = Some(loaded);
                        self.intake_review_scroll_raw = 0;
                        self.intake_review_scroll_opt = 0;
                        self.intake_review_focus = IntakeReviewFocus::Raw;
                        return Ok(());
                    }

                    // Fallback: read-only view scraped from the orrchestrator inbox.
                    let inbox_path = self
                        .projects_dir
                        .join("orrchestrator")
                        .join("instructions_inbox.md");
                    let optimized = if let Ok(inbox) = std::fs::read_to_string(&inbox_path) {
                        let source_marker = format!("plans/{}", idea.filename);
                        if inbox.contains(&source_marker) {
                            let mut in_block = false;
                            let mut block = String::new();
                            for line in inbox.lines() {
                                if line.contains(&source_marker) {
                                    in_block = true;
                                }
                                if in_block {
                                    block.push_str(line);
                                    block.push('\n');
                                }
                            }
                            if block.is_empty() {
                                format!("(no instructions found for {})", idea.filename)
                            } else {
                                block
                            }
                        } else {
                            format!("(no instructions found for {})", idea.filename)
                        }
                    } else {
                        "(no instructions_inbox.md found)".into()
                    };
                    self.intake_review = Some(orrch_core::IntakeReview {
                        raw,
                        optimized,
                        source_idea: Some(idea.filename.clone()),
                        workspace,
                        source_path: inbox_path,
                    });
                    self.intake_review_scroll_raw = 0;
                    self.intake_review_scroll_opt = 0;
                    self.intake_review_focus = IntakeReviewFocus::Raw;
                }
            }
            KeyCode::Char('d') => {
                // Delete only if duplicate (warn otherwise)
                if let Some(idea) = self.ideas.get(self.idea_selected) {
                    if idea.pipeline.is_submitted() {
                        self.notify(
                            "Cannot delete: already in pipeline. Use only for duplicates.".into(),
                        );
                    } else {
                        let path = idea.path.clone();
                        let _ = std::fs::remove_file(&path);
                        let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                        self.ideas = orrch_core::vault::load_ideas(&vault);
                        self.idea_selected =
                            self.idea_selected.min(self.ideas.len().saturating_sub(1));
                        self.notify("Deleted (duplicate cleanup)".into());
                    }
                }
            }
            KeyCode::Char('c') => {
                // Mark selected idea as fully implemented (manual override for
                // ideas whose instructions landed without tracked targets).
                if let Some(idea) = self.ideas.get(self.idea_selected)
                    && idea.pipeline.is_submitted()
                    && !idea.pipeline.is_complete()
                {
                    let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                    let _ =
                        orrch_core::vault::update_pipeline_progress(&vault, &idea.filename, 100);
                    self.ideas = orrch_core::vault::load_ideas(&vault);
                    self.notify("Marked complete".into());
                }
            }
            KeyCode::Char('X') => {
                // Retract a stuck submission — resets progress to 0 and clears
                // submitted_at so the idea can be re-submitted via 's'.
                if let Some(idea) = self.ideas.get(self.idea_selected)
                    && idea.pipeline.is_submitted()
                    && !idea.pipeline.is_complete()
                {
                    let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                    let _ = orrch_core::vault::update_pipeline_progress(&vault, &idea.filename, 0);
                    self.ideas = orrch_core::vault::load_ideas(&vault);
                    self.notify("Submission retracted — ready to re-submit".into());
                }
            }
            KeyCode::Char('i') => {
                // Toggle audit trail expansion for the selected idea
                if self.ideas_audit_expanded == Some(self.idea_selected) {
                    self.ideas_audit_expanded = None;
                } else {
                    self.ideas_audit_expanded = Some(self.idea_selected);
                }
            }
            KeyCode::Esc => {
                if self.ideas_audit_expanded.is_some() {
                    self.ideas_audit_expanded = None;
                }
            }
            KeyCode::Up => {
                if self.idea_selected == 0 {
                    self.focus_depth = self.content_depth() - 1;
                } else {
                    self.idea_selected -= 1;
                }
            }
            KeyCode::Down
                if !self.ideas.is_empty() && self.idea_selected < self.ideas.len() - 1 =>
            {
                self.idea_selected += 1;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_intake_review(&mut self, key: KeyCode) -> Result<()> {
        // Esc is handled in handle_key before global dispatch
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Tab => {
                self.intake_review_focus = match self.intake_review_focus {
                    IntakeReviewFocus::Raw => IntakeReviewFocus::Optimized,
                    IntakeReviewFocus::Optimized => IntakeReviewFocus::Raw,
                };
            }
            KeyCode::Up => match self.intake_review_focus {
                IntakeReviewFocus::Raw => {
                    self.intake_review_scroll_raw = self.intake_review_scroll_raw.saturating_sub(1)
                }
                IntakeReviewFocus::Optimized => {
                    self.intake_review_scroll_opt = self.intake_review_scroll_opt.saturating_sub(1)
                }
            },
            KeyCode::Down => match self.intake_review_focus {
                IntakeReviewFocus::Raw => self.intake_review_scroll_raw += 1,
                IntakeReviewFocus::Optimized => self.intake_review_scroll_opt += 1,
            },
            KeyCode::Char('e') => {
                // Edit optimized text in nvim. Scratch file lives in the
                // per-idea workspace so concurrent reviews never collide.
                if let Some(review) = &self.intake_review {
                    let edit_path = review.workspace.join("intake_optimized_edit.md");
                    if let Some(parent) = edit_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&edit_path, &review.optimized);
                    self.vim_request = Some(VimRequest {
                        file: edit_path,
                        kind: VimKind::IntakeReview,
                        title: "[Intake Review] Edit optimized instructions".to_string(),
                    });
                }
            }
            KeyCode::Char('y') => {
                // Confirm review. Side effects beyond writing the decision:
                //   1. Scan the optimized text for `NEW PROJECT:` directives
                //      and scaffold each one that doesn't already exist. This
                //      runs BEFORE routing so the word-boundary matcher in
                //      feedback::identify_target_projects will naturally
                //      pick up the new project on its next pass.
                //   2. Bump the source idea's vault progress to 50. This
                //      marks the intake as complete (instructions
                //      distributed); the gradient stays in the yellow band
                //      until implementation progress is recorded.
                //   3. Spawn a continuation session to run skill steps 5-7
                //      (route → append inboxes → PM incorporate). The
                //      original intake session has already exited.
                if let Some(review) = self.intake_review.take() {
                    let source_idea = review.source_idea.clone();
                    let workspace = review.workspace.clone();
                    let optimized = review.optimized.clone();

                    // Step 1: new-project detection + scaffolding
                    let directives = orrch_core::detect_new_project_directives(&optimized);
                    let mut scaffolded: Vec<String> = Vec::new();
                    let mut scaffold_errors: Vec<String> = Vec::new();
                    for directive in &directives {
                        let slug = orrch_core::slugify_project_name(&directive.name);
                        if slug.is_empty() {
                            continue;
                        }
                        let target = self.projects_dir.join(&slug);
                        if target.exists() {
                            // Already exists — routing will find it naturally.
                            continue;
                        }
                        let scaffold = orrch_core::ProjectScaffold {
                            name: &directive.name,
                            scope: orrch_core::Scope::Private,
                            temperature: Temperature::Cold,
                            summary: &directive.summary,
                        };
                        match orrch_core::create_project_scaffold(&self.projects_dir, &scaffold) {
                            Ok(_) => scaffolded.push(slug),
                            Err(e) => scaffold_errors.push(format!("{}: {e}", directive.name)),
                        }
                    }

                    match orrch_core::write_intake_decision(&review, "confirmed", &review.optimized)
                    {
                        Ok(_) => {
                            // Reload projects so any newly scaffolded ones
                            // appear immediately in the Oversee/Plans panels
                            // before the user looks again.
                            if !scaffolded.is_empty() {
                                self.projects = orrch_core::load_projects(&self.projects_dir);
                                self.plans_refresh_project_list();
                            }

                            if let Some(idea_filename) = source_idea {
                                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                                let _ = orrch_core::vault::update_pipeline_progress(
                                    &vault,
                                    &idea_filename,
                                    50,
                                );
                                self.ideas = orrch_core::vault::load_ideas(&vault);

                                // Continuation session: run skill steps 5-7
                                // against the confirmed review. The goal
                                // string surfaces any scaffolded projects so
                                // the Claude session knows about them when
                                // routing.
                                let project_dir = self.projects_dir.join("orrchestrator");
                                let _scaffolded_hint = if scaffolded.is_empty() {
                                    String::new()
                                } else {
                                    format!(
                                        "\n\nNote: the following new project(s) were scaffolded \
                                         BEFORE routing and should be treated as valid targets: {}.",
                                        scaffolded.join(", ")
                                    )
                                };
                                let goal = format!(
                                    "Call MCP tool `mcp__orrchestrator__continue_intake` with workspace=\"{}\" source_idea=\"{}\" to complete the instruction intake pipeline (steps 5-7: route to projects, append to inboxes, PM incorporates into PLAN.md).",
                                    workspace.display(),
                                    idea_filename
                                );
                                let stem = idea_filename.trim_end_matches(".md");
                                let cont_name = format!("intake-cont-{stem}");
                                let _ = self.spawn_session_named(
                                    &project_dir,
                                    BackendKind::Claude,
                                    Some(&goal),
                                    Some(&cont_name),
                                );
                            }

                            // User-facing notification reflects what actually happened.
                            let mut msg =
                                String::from("Intake confirmed — distribution session spawned");
                            if !scaffolded.is_empty() {
                                msg.push_str(&format!(" (scaffolded: {})", scaffolded.join(", ")));
                            }
                            if !scaffold_errors.is_empty() {
                                msg.push_str(&format!(
                                    " (scaffold errors: {})",
                                    scaffold_errors.join("; ")
                                ));
                            }
                            self.notify(msg);
                        }
                        Err(e) => self.notify(format!("Failed to confirm: {e}")),
                    }
                    self.intake_review_scroll_raw = 0;
                    self.intake_review_scroll_opt = 0;
                }
            }
            KeyCode::Char('N') => {
                // Reject review (capital N to avoid accidental rejection).
                // Resets the source idea's vault progress to 0 so the user
                // can re-edit and re-submit it.
                if let Some(review) = self.intake_review.take() {
                    let source_idea = review.source_idea.clone();
                    match orrch_core::write_intake_decision(&review, "rejected", &review.optimized)
                    {
                        Ok(_) => {
                            if let Some(idea_filename) = source_idea {
                                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                                let _ = orrch_core::vault::update_pipeline_progress(
                                    &vault,
                                    &idea_filename,
                                    0,
                                );
                                self.ideas = orrch_core::vault::load_ideas(&vault);
                            }
                            self.notify("Intake review rejected — idea returned to draft".into());
                        }
                        Err(e) => self.notify(format!("Failed to reject: {e}")),
                    }
                    self.intake_review_scroll_raw = 0;
                    self.intake_review_scroll_opt = 0;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn key_projects(&mut self, key: KeyCode) -> Result<()> {
        self.categorize_projects();

        // If we're inside a project (browsing sessions + files), handle that first
        if self.tree_browsing
            && let Some(pidx) = self.tree_project
        {
            return self.key_inside_project(key, pidx);
        }

        let _count = self.projects.len()
            + self
                .facilities
                .iter()
                .map(|f| 1 + f.sub_projects.len())
                .sum::<usize>();
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('n') => {
                if let Some(pidx) = self.selected_project_index() {
                    self.spawn_project_idx = pidx;
                } else if !self.projects.is_empty() {
                    self.spawn_project_idx = 0;
                }
                self.spawn_goal_text.clear();
                self.spawn_goal_from_roadmap = None;
                self.spawn_agent_idx = 0;
                self.spawn_workforce_idx = 0;
                self.sub = SubView::SpawnGoal;
            }
            KeyCode::Char('N') => {
                // Multi-spawn: spawn a session for each open roadmap item
                if let Some(pidx) = self.selected_project_index()
                    && let Some(proj) = self.projects.get(pidx)
                {
                    let open_items: Vec<String> = proj
                        .open_roadmap_items()
                        .iter()
                        .map(|item| item.title.clone())
                        .collect();
                    let path = proj.path.clone();
                    let name = proj.name.clone();
                    let count = open_items.len();
                    if count == 0 {
                        self.notify(format!("{name}: no open roadmap items"));
                    } else {
                        let mut spawned = 0;
                        for goal in open_items {
                            if self
                                .spawn_session(&path, BackendKind::Claude, Some(&goal))
                                .is_ok()
                            {
                                spawned += 1;
                            }
                        }
                        self.notify(format!(
                            "{name}: spawned {spawned}/{count} parallel pipelines"
                        ));
                    }
                }
            }
            KeyCode::Char('P') => {
                // New project wizard
                self.new_project_name.clear();
                self.new_project_scope = orrch_core::Scope::Private;
                self.new_project_temp = Temperature::Hot;
                self.new_project_error = None;
                self.sub = SubView::NewProjectName;
            }
            KeyCode::Char('a') => {
                self.open_action_menu();
            }
            KeyCode::Char('g') => {
                // Quick git commit+push for selected project
                if let Some(pidx) = self.selected_project_index() {
                    let (name, path) = {
                        let proj = &self.projects[pidx];
                        (proj.name.clone(), proj.path.clone())
                    };
                    let status = orrch_core::git::check_status(&path);
                    if !status.has_repo {
                        self.notify(format!("{name}: no git repo"));
                    } else if status.dirty_count == 0 && status.unpushed == 0 {
                        self.notify(format!("{name}: clean"));
                    } else {
                        match orrch_core::git::spawn_commit_session(&path, &name) {
                            Ok(session) => self.notify(format!("{name}: committing ({session})")),
                            Err(e) => self.notify(format!("{name}: {e}")),
                        }
                    }
                }
            }
            KeyCode::Char('r') | KeyCode::F(2) => {
                // 94c / OPT-014: if a project is selected, open rename dialog; otherwise reload
                if let Some(pidx) = self.selected_project_index() {
                    if let Some(proj) = self.projects.get(pidx) {
                        self.rename_buffer = proj.name.clone();
                        self.sub = SubView::RenameProject(pidx);
                    } else {
                        self.reload_projects();
                        self.notify("Reloaded".into());
                    }
                } else {
                    self.reload_projects();
                    self.notify("Reloaded".into());
                }
            }
            KeyCode::Char('f') => {
                self.request_vim(VimKind::GlobalFeedback);
            }
            KeyCode::Char('t') => {
                if let Some(pidx) = self.selected_project_index() {
                    let msg = if let Some(proj) = self.projects.get_mut(pidx) {
                        proj.color_tag = proj.color_tag.cycle();
                        proj.save_color_tag();
                        let tag = if proj.color_tag == ColorTag::None {
                            "none"
                        } else {
                            proj.color_tag.label()
                        };
                        Some(format!("{}: {tag}", proj.name))
                    } else {
                        None
                    };
                    if let Some(m) = msg {
                        self.notify(m);
                    }
                }
            }
            KeyCode::Tab => {
                // Tab now does nothing — use → to enter projects
            }
            KeyCode::Char('D') => {
                if let Some(pidx) = self.selected_project_index() {
                    self.sub = SubView::ConfirmDeprecate(pidx);
                }
            }
            KeyCode::Char('V') => {
                // VIS-001: open the scope-visibility toggle popup.
                self.scope_visibility_selected = 0;
                self.sub = SubView::ScopeVisibility;
            }
            KeyCode::Char('C') => {
                if let Some(pidx) = self.selected_project_index() {
                    self.sub = SubView::ConfirmComplete(pidx);
                }
            }
            KeyCode::Char('w') => {
                // Open workflow picker
                self.workflow_choices = orrch_core::windows::list_workflows();
                if self.workflow_choices.is_empty() {
                    self.notify("No workflow scripts found (run_*.sh in library/tools/)".into());
                } else {
                    self.workflow_picker_idx = 0;
                    self.sub = SubView::WorkflowPicker;
                }
            }
            KeyCode::Char('x') => {
                // Remove a production entry (mark as non-release)
                let map = self.build_list_map();
                if let Some(ListEntry::ProductionVersion(vidx)) = map.get(self.project_selected) {
                    let vidx = *vidx;
                    if let Some(v) = self.production_versions.get(vidx) {
                        // Write a marker file to exclude from production
                        let marker = v.path.join(".orrnorelease");
                        let _ = std::fs::write(&marker, "removed from production");
                        let name = format!("{} {}", v.project_name, v.version);
                        self.production_versions.remove(vidx);
                        self.notify(format!("{name} removed from production"));
                    }
                }
            }
            KeyCode::Char('s') => {
                // Toggle hot/cold
                if let Some(pidx) = self.selected_project_index()
                    && let Some(proj) = self.projects.get_mut(pidx)
                {
                    proj.temperature = match proj.temperature {
                        Temperature::Hot => Temperature::Cold,
                        Temperature::Cold => Temperature::Hot,
                        Temperature::Ignored => Temperature::Cold,
                    };
                    proj.save_temperature();
                    let label = proj.temperature.label();
                    let name = proj.name.clone();
                    self.categorize_projects();
                    self.notify(format!("{name} → {label}"));
                }
            }
            KeyCode::Char('S') => {
                // Cycle scope: personal → private → public → commercial
                if let Some(pidx) = self.selected_project_index() {
                    let msg = if let Some(proj) = self.projects.get_mut(pidx) {
                        proj.scope = proj.scope.cycle();
                        proj.save_scope();
                        Some(format!("{}: [{}]", proj.name, proj.scope.label()))
                    } else {
                        None
                    };
                    if let Some(m) = msg {
                        self.notify(m);
                    }
                }
            }
            KeyCode::Char('l') => {
                // OPT-013: Cycle lifecycle stage: active → maintenance → archived → deprecated → active
                if let Some(pidx) = self.selected_project_index() {
                    let msg = if let Some(proj) = self.projects.get_mut(pidx) {
                        proj.lifecycle_stage = proj.lifecycle_stage.cycle();
                        proj.save_lifecycle_stage();
                        Some(format!(
                            "{}: lifecycle={}",
                            proj.name,
                            proj.lifecycle_stage.label()
                        ))
                    } else {
                        None
                    };
                    if let Some(m) = msg {
                        self.notify(m);
                    }
                }
            }
            KeyCode::Char('i') => {
                // Ignore (only for cold projects)
                if let Some(pidx) = self.selected_project_index()
                    && let Some(proj) = self.projects.get_mut(pidx)
                    && proj.temperature == Temperature::Cold
                {
                    proj.temperature = Temperature::Ignored;
                    proj.save_temperature();
                    let name = proj.name.clone();
                    self.categorize_projects();
                    self.notify(format!("{name} → ignored"));
                }
            }
            KeyCode::Enter => {
                let map = self.build_list_map();
                if let Some(entry) = map.get(self.project_selected) {
                    match entry {
                        ListEntry::Project(idx) => {
                            let idx = *idx;
                            self.session_selected = 0;
                            self.roadmap_selected = 0;
                            self.roadmap_scroll = 0;
                            // OPT-004: always enter SectionSelect mode
                            self.detail_focus = DetailFocus::SectionSelect;
                            self.section_cursor = if self
                                .projects
                                .get(idx)
                                .is_some_and(|p| !p.roadmap.is_empty())
                            {
                                SectionCursor::Roadmap
                            } else {
                                SectionCursor::Sessions
                            };
                            if let Some(proj) = self.projects.get(idx) {
                                self.browser_open(&proj.path.clone());
                            }
                            self.sub = SubView::ProjectDetail(idx);
                        }
                        ListEntry::DeprecatedFolder => {
                            let dep_dir = self.projects_dir.join("deprecated");
                            self.dep_path = dep_dir.clone();
                            self.dep_root = dep_dir;
                            self.dep_parent_entries = orrch_core::list_directory(&self.dep_path);
                            self.dep_parent_selected = 0;
                            self.dep_in_child = false;
                            self.dep_refresh_child();
                            self.dep_refresh_preview();
                            self.sub = SubView::DeprecatedBrowser;
                        }
                        ListEntry::SubProject(fi, si) => {
                            if let Some(facility) = self.facilities.get(*fi)
                                && let Some(sub) = facility.sub_projects.get(*si)
                            {
                                self.browser_open(&sub.path.clone());
                                // Use a special detail view — for now open as browser
                                self.sub = SubView::DeprecatedBrowser; // reuse for read-only browse
                            }
                        }
                        _ => {} // section headers, facility headers — no action
                    }
                }
            }
            KeyCode::Up => {
                if self.project_selected == 0 {
                    self.focus_depth = 0;
                } else {
                    self.project_selected -= 1;
                }
            }
            KeyCode::Down => {
                let map = self.build_list_map();
                if !map.is_empty() && self.project_selected < map.len() - 1 {
                    self.project_selected += 1;
                }
            }
            KeyCode::Right => {
                // OPT-005: → on a project = open project detail view (same as Enter)
                let map = self.build_list_map();
                if let Some(entry) = map.get(self.project_selected)
                    && let ListEntry::Project(idx) = entry
                {
                    let idx = *idx;
                    // OPT-004: always enter SectionSelect mode
                    self.detail_focus = DetailFocus::SectionSelect;
                    self.section_cursor = if self
                        .projects
                        .get(idx)
                        .is_some_and(|p| !p.roadmap.is_empty())
                    {
                        SectionCursor::Roadmap
                    } else {
                        SectionCursor::Sessions
                    };
                    if let Some(proj) = self.projects.get(idx) {
                        self.browser_open(&proj.path.clone());
                    }
                    self.sub = SubView::ProjectDetail(idx);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle keys when the cursor is inside an expanded project.
    /// The flat item list is: [sessions...] [directory entries...]
    /// tree_selected indexes into this combined list.
    fn key_inside_project(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        // Build the combined item list: sessions first, then directory tree nodes
        let proj_path = self
            .projects
            .get(proj_idx)
            .map(|p| p.path.clone())
            .unwrap_or_default();
        let session_count = self.sessions_for_project(&proj_path).len()
            + self.external_sessions_for_project(&proj_path).len();
        let tree_nodes = self.build_tree(proj_idx);
        let total_items = session_count + tree_nodes.len();

        let in_sessions = self.tree_selected < session_count;
        let tree_offset = self.tree_selected.saturating_sub(session_count);

        match key {
            KeyCode::Left => {
                if !in_sessions {
                    // In the file tree — check if we can collapse a parent dir
                    if let Some(node) = tree_nodes.get(tree_offset) {
                        if node.depth > 0 {
                            // Collapse the parent directory
                            if let Some(parent) = node.path.parent() {
                                let rel = parent
                                    .strip_prefix(&proj_path)
                                    .unwrap_or(parent)
                                    .to_path_buf();
                                self.tree_toggle_dir(proj_idx, &rel);
                                // Move selection to the parent dir entry
                                let new_nodes = self.build_tree(proj_idx);
                                let parent_pos = new_nodes
                                    .iter()
                                    .position(|n| n.path == *parent)
                                    .unwrap_or(0);
                                self.tree_selected = session_count + parent_pos;
                                self.update_tree_preview(proj_idx);
                                return Ok(());
                            }
                        }
                        // At tree depth 0 with expanded dir — collapse it
                        if node.is_dir && node.expanded {
                            let rel = node
                                .path
                                .strip_prefix(&proj_path)
                                .unwrap_or(&node.path)
                                .to_path_buf();
                            self.tree_toggle_dir(proj_idx, &rel);
                            self.update_tree_preview(proj_idx);
                            return Ok(());
                        }
                    }
                }
                // At top of project or sessions — exit project, collapse it
                self.tree_browsing = false;
                self.tree_project = None;
                self.tree_preview.clear();
                self.expanded_projects.remove(&proj_idx);
            }
            KeyCode::Esc => {
                // Always exit project immediately
                self.tree_browsing = false;
                self.tree_project = None;
                self.tree_preview.clear();
                self.expanded_projects.remove(&proj_idx);
            }
            KeyCode::Up => {
                if self.tree_selected > 0 {
                    self.tree_selected -= 1;
                    self.update_tree_preview(proj_idx);
                } else {
                    // At the very top — exit project
                    self.tree_browsing = false;
                    self.tree_project = None;
                    self.tree_preview.clear();
                    self.expanded_projects.remove(&proj_idx);
                }
            }
            KeyCode::Down => {
                if total_items > 0 && self.tree_selected < total_items - 1 {
                    self.tree_selected += 1;
                    self.update_tree_preview(proj_idx);
                }
            }
            KeyCode::Right => {
                if !in_sessions {
                    // In file tree — expand directory
                    if let Some(node) = tree_nodes.get(tree_offset)
                        && node.is_dir
                        && !node.expanded
                    {
                        let rel = node
                            .path
                            .strip_prefix(&proj_path)
                            .unwrap_or(&node.path)
                            .to_path_buf();
                        self.tree_expanded.entry(proj_idx).or_default().insert(rel);
                        // Move selection into the expanded dir (first child)
                        let new_nodes = self.build_tree(proj_idx);
                        if let Some(next) = new_nodes
                            .iter()
                            .position(|n| n.depth > node.depth && n.path.starts_with(&node.path))
                        {
                            self.tree_selected = session_count + next;
                        }
                        self.update_tree_preview(proj_idx);
                    }
                }
                // In sessions section, right does nothing (sessions aren't expandable)
            }
            KeyCode::Enter => {
                if in_sessions {
                    // Open session detail / external session log
                    if let Some(proj) = self.projects.get(proj_idx) {
                        let managed = self.sessions_for_project(&proj.path);
                        let managed_count = managed.len();
                        if self.tree_selected < managed_count {
                            if let Some(s) = managed.get(self.tree_selected) {
                                let sid = s.sid.clone();
                                let all = self.pm.sessions();
                                if let Some(gi) = all.iter().position(|gs| gs.sid == sid) {
                                    self.sub = SubView::SessionFocus(gi);
                                }
                            }
                        } else {
                            let ext_idx = self.tree_selected - managed_count;
                            let externals = self.external_sessions_for_project(&proj.path);
                            if let Some(ext) = externals.get(ext_idx) {
                                let pid = ext.pid;
                                self.ext_log_cache =
                                    orrch_core::session_log::format_session_log(pid, 50);
                                self.ext_log_scroll =
                                    self.ext_log_cache.lines().count().saturating_sub(1);
                                self.sub = SubView::ExternalSessionView(pid);
                            }
                        }
                    }
                } else {
                    // In file tree — open editable files in nvim
                    if let Some(node) = tree_nodes.get(tree_offset) {
                        if node.is_editable {
                            let kind = VimKind::ProjectFeedback(proj_idx);
                            let title = self.vim_title(&kind);
                            self.vim_request = Some(VimRequest {
                                file: node.path.clone(),
                                kind,
                                title,
                            });
                        } else if node.is_dir {
                            // Enter on a directory = expand it
                            let rel = node
                                .path
                                .strip_prefix(&proj_path)
                                .unwrap_or(&node.path)
                                .to_path_buf();
                            self.tree_expanded.entry(proj_idx).or_default().insert(rel);
                            let new_nodes = self.build_tree(proj_idx);
                            if let Some(next) = new_nodes.iter().position(|n| {
                                n.depth > node.depth && n.path.starts_with(&node.path)
                            }) {
                                self.tree_selected = session_count + next;
                            }
                            self.update_tree_preview(proj_idx);
                        }
                    }
                }
            }
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('a') => self.open_action_menu(),
            KeyCode::Char('n') => {
                self.spawn_project_idx = proj_idx;
                self.spawn_goal_text.clear();
                self.spawn_goal_from_roadmap = None;
                self.spawn_agent_idx = 0;
                self.spawn_workforce_idx = 0;
                self.sub = SubView::SpawnGoal;
            }
            KeyCode::Char('x') => {
                // Kill selected session (only in sessions section)
                if in_sessions && let Some(proj) = self.projects.get(proj_idx) {
                    let sessions = self.sessions_for_project(&proj.path);
                    if let Some(s) = sessions.get(self.tree_selected) {
                        let sid = s.sid.clone();
                        self.pm.kill_session(&sid);
                    }
                }
            }
            // OPT-014: rename the selected file/directory in the Oversee tree.
            // Only active when focus is inside the file tree (not the sessions section).
            KeyCode::Char('r') | KeyCode::F(2) => {
                if !in_sessions && let Some(node) = tree_nodes.get(tree_offset) {
                    // Don't let users rename the project root itself via the tree
                    // (project rename is handled by RenameProject from the main list).
                    let proj_root = self.projects.get(proj_idx).map(|p| p.path.clone());
                    if proj_root.as_ref() == Some(&node.path) {
                        self.notify("Select a child file/dir to rename; project rename is on the main project list".into());
                    } else {
                        let base_name = node
                            .path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        self.rename_buffer = base_name;
                        self.sub = SubView::RenameFile {
                            proj_idx,
                            tree_idx: tree_offset,
                        };
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    // Production is now a section in Projects, not a separate panel.
    #[allow(dead_code)]
    fn key_production(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up => {
                if self.production_selected == 0 {
                    self.focus_depth = 0;
                } else {
                    self.production_selected -= 1;
                }
            }
            KeyCode::Down
                if !self.production_versions.is_empty()
                    && self.production_selected < self.production_versions.len() - 1 =>
            {
                self.production_selected += 1;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_project_detail(&mut self, key: KeyCode) -> Result<()> {
        let proj_idx = if let SubView::ProjectDetail(idx) = self.sub {
            idx
        } else {
            return Ok(());
        };

        // Global commands always available
        match key {
            KeyCode::Esc => {
                // OPT-004: Esc exits item-nav back to SectionSelect, or leaves detail entirely
                if self.detail_focus != DetailFocus::SectionSelect {
                    self.detail_focus = DetailFocus::SectionSelect;
                } else {
                    self.sub = SubView::List;
                }
                return Ok(());
            }
            // Left: from item-level nav → SectionSelect; from SectionSelect → back to list
            KeyCode::Left if self.detail_focus == DetailFocus::SectionSelect => {
                self.sub = SubView::List;
                return Ok(());
            }
            KeyCode::Left if self.detail_focus != DetailFocus::Browser => {
                // Exit item-level nav back to section-select
                self.detail_focus = DetailFocus::SectionSelect;
                return Ok(());
            }
            KeyCode::Char('a') => {
                self.open_action_menu();
                return Ok(());
            }
            KeyCode::Char('L') => {
                // OPT-005: open logo path input popup
                let current = self
                    .projects
                    .get(proj_idx)
                    .and_then(|p| p.logo_path.clone())
                    .unwrap_or_default();
                self.logo_path_input = current;
                self.sub = SubView::SetLogoPath(proj_idx);
                return Ok(());
            }
            KeyCode::Char('f') | KeyCode::Char('e') => {
                self.request_vim(VimKind::ProjectFeedback(proj_idx));
                return Ok(());
            }
            KeyCode::Char('m') => {
                self.request_vim(VimKind::MasterPlanAppend(proj_idx));
                return Ok(());
            }
            KeyCode::Char('P') => {
                // Direct PM interaction: spawn a Claude session invoking the
                // pm-plan-edit skill so the user can edit PLAN.md via natural
                // language. Item #51.
                if let Some(proj) = self.projects.get(proj_idx) {
                    let path = proj.path.clone();
                    let goal = "/agent:project_manager use the pm-plan-edit skill to continue editing PLAN.md per user instructions";
                    let _ = self.spawn_session(&path, BackendKind::Claude, Some(goal));
                }
                return Ok(());
            }
            KeyCode::Char('n') => {
                self.spawn_project_idx = proj_idx;
                self.spawn_goal_text.clear();
                self.spawn_goal_from_roadmap = None;
                self.spawn_agent_idx = 0;
                self.spawn_workforce_idx = 0;
                self.sub = SubView::SpawnGoal;
                return Ok(());
            }
            KeyCode::Char('w') => {
                // Show tmux window count for this project
                if let Some(proj) = self.projects.get(proj_idx) {
                    let name = proj.name.clone();
                    let windows = orrch_core::windows::list_tmux_windows();
                    let proj_windows: Vec<_> = windows
                        .iter()
                        .filter(|w| w.name.contains(&name) || w.cwd.ends_with(&format!("/{name}")))
                        .collect();
                    if proj_windows.is_empty() {
                        self.notify(format!("{name}: no tmux sessions"));
                    } else {
                        self.notify(format!("{name}: {} tmux window(s)", proj_windows.len()));
                    }
                }
                return Ok(());
            }
            KeyCode::Tab => {
                // Cycle focus: SectionSelect → Roadmap → Sessions → Browser → SectionSelect
                let has_roadmap = self
                    .projects
                    .get(proj_idx)
                    .is_some_and(|p| !p.roadmap.is_empty());
                self.detail_focus = match self.detail_focus {
                    DetailFocus::SectionSelect => {
                        if has_roadmap {
                            DetailFocus::Roadmap
                        } else {
                            DetailFocus::Sessions
                        }
                    }
                    DetailFocus::Roadmap => DetailFocus::Sessions,
                    DetailFocus::Sessions => DetailFocus::Browser,
                    DetailFocus::Browser => DetailFocus::SectionSelect,
                };
                return Ok(());
            }
            _ => {}
        }

        match self.detail_focus {
            DetailFocus::SectionSelect => self.key_section_select(key, proj_idx),
            DetailFocus::Roadmap => self.key_detail_roadmap(key, proj_idx),
            DetailFocus::Sessions => self.key_detail_sessions(key, proj_idx),
            DetailFocus::Browser => {
                // Down at bottom of browser: don't wrap, just stay
                // Up at top of browser: switch to SectionSelect
                if key == KeyCode::Up && self.browser_parent_selected == 0 && !self.browser_in_child
                {
                    self.detail_focus = DetailFocus::SectionSelect;
                    self.section_cursor = SectionCursor::Browser;
                    return Ok(());
                }
                self.key_browser_in_detail(key, proj_idx)
            }
        }
    }

    /// OPT-004: Section-level cursor navigation in project detail.
    fn key_section_select(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        let has_roadmap = self
            .projects
            .get(proj_idx)
            .is_some_and(|p| !p.roadmap.is_empty());
        let sections: Vec<SectionCursor> = if has_roadmap {
            vec![
                SectionCursor::Roadmap,
                SectionCursor::Sessions,
                SectionCursor::Browser,
            ]
        } else {
            vec![SectionCursor::Sessions, SectionCursor::Browser]
        };
        match key {
            KeyCode::Up => {
                if let Some(pos) = sections.iter().position(|&s| s == self.section_cursor) {
                    if pos > 0 {
                        self.section_cursor = sections[pos - 1];
                    } else {
                        // OPT-004: Up at top section → exit project detail
                        self.sub = SubView::List;
                    }
                } else {
                    // cursor fell off the list — also exit
                    self.sub = SubView::List;
                }
            }
            KeyCode::Down => {
                if let Some(pos) = sections.iter().position(|&s| s == self.section_cursor)
                    && pos + 1 < sections.len()
                {
                    self.section_cursor = sections[pos + 1];
                }
            }
            KeyCode::Right | KeyCode::Enter => {
                // Drill into the highlighted section
                self.detail_focus = match self.section_cursor {
                    SectionCursor::Roadmap => DetailFocus::Roadmap,
                    SectionCursor::Sessions => DetailFocus::Sessions,
                    SectionCursor::Browser => DetailFocus::Browser,
                };
            }
            _ => {}
        }
        Ok(())
    }

    /// OPT-003: Visible row count for the roadmap panel in project detail.
    /// Must stay in sync with the layout in `draw_project_detail`
    /// (`roadmap_height = roadmap_len.min(12) + 3`, minus 2 border rows).
    fn roadmap_visible_height(roadmap_len: usize) -> usize {
        roadmap_len.min(12).saturating_add(1).max(1)
    }

    fn key_detail_roadmap(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        let roadmap_len = self
            .projects
            .get(proj_idx)
            .map(|p| p.roadmap.len())
            .unwrap_or(0);
        if roadmap_len == 0 {
            self.detail_focus = DetailFocus::SectionSelect;
            self.section_cursor = SectionCursor::Sessions;
            return Ok(());
        }

        match key {
            KeyCode::Up => {
                if self.roadmap_selected == 0 {
                    // At top of roadmap → back to SectionSelect
                    self.detail_focus = DetailFocus::SectionSelect;
                    self.section_cursor = SectionCursor::Roadmap;
                } else {
                    self.roadmap_selected = self.roadmap_selected.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if self.roadmap_selected + 1 < roadmap_len {
                    self.roadmap_selected += 1;
                } else {
                    // Past last roadmap item → back to SectionSelect (OPT-004)
                    self.detail_focus = DetailFocus::SectionSelect;
                    self.section_cursor = SectionCursor::Roadmap;
                }
            }
            KeyCode::Char('s') => {
                // Cycle feature status forward
                if let Some(proj) = self.projects.get_mut(proj_idx)
                    && let Some(item) = proj.roadmap.get_mut(self.roadmap_selected)
                {
                    let old = item.status;
                    item.status = old.cycle_forward();
                    if item.status != old
                        && let Some(ref plan_file) = proj.meta.plan_file
                    {
                        let plan_path = proj.path.join(plan_file);
                        let title = item.title.clone();
                        let new_status = item.status;
                        if let Err(e) = orrch_core::update_feature_status_in_plan(
                            &plan_path, &title, new_status,
                        ) {
                            self.notify(format!("Failed to update plan: {e}"));
                        } else {
                            self.notify(format!(
                                "{}: {} → {}",
                                title,
                                old.label(),
                                new_status.label()
                            ));
                        }
                    }
                }
            }
            KeyCode::Char('S') => {
                // Cycle feature status backward
                if let Some(proj) = self.projects.get_mut(proj_idx)
                    && let Some(item) = proj.roadmap.get_mut(self.roadmap_selected)
                {
                    let old = item.status;
                    item.status = old.cycle_backward();
                    if item.status != old
                        && let Some(ref plan_file) = proj.meta.plan_file
                    {
                        let plan_path = proj.path.join(plan_file);
                        let title = item.title.clone();
                        let new_status = item.status;
                        if let Err(e) = orrch_core::update_feature_status_in_plan(
                            &plan_path, &title, new_status,
                        ) {
                            self.notify(format!("Failed to update plan: {e}"));
                        } else {
                            self.notify(format!(
                                "{}: {} → {}",
                                title,
                                old.label(),
                                new_status.label()
                            ));
                        }
                    }
                }
            }
            KeyCode::PageDown => {
                // Scroll roadmap view down by the visible page.
                let page = Self::roadmap_visible_height(roadmap_len);
                let max_scroll = roadmap_len.saturating_sub(1);
                self.roadmap_scroll = (self.roadmap_scroll + page).min(max_scroll);
                // Keep selection in visible range
                if self.roadmap_selected < self.roadmap_scroll {
                    self.roadmap_selected = self.roadmap_scroll;
                }
            }
            KeyCode::PageUp => {
                // Scroll roadmap view up by the visible page.
                let page = Self::roadmap_visible_height(roadmap_len);
                self.roadmap_scroll = self.roadmap_scroll.saturating_sub(page);
                // Keep selection in visible range
                if self.roadmap_selected >= self.roadmap_scroll + page {
                    self.roadmap_selected = self.roadmap_scroll + page - 1;
                }
            }
            _ => {}
        }
        // OPT-003: keep scroll in sync with selection (both directions)
        let visible_height = Self::roadmap_visible_height(roadmap_len);
        if self.roadmap_selected < self.roadmap_scroll {
            self.roadmap_scroll = self.roadmap_selected;
        } else if self.roadmap_selected >= self.roadmap_scroll + visible_height {
            self.roadmap_scroll = self.roadmap_selected + 1 - visible_height;
        }
        // Clamp scroll
        let max_scroll = roadmap_len.saturating_sub(1);
        if self.roadmap_scroll > max_scroll {
            self.roadmap_scroll = max_scroll;
        }
        Ok(())
    }

    fn key_detail_sessions(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        let session_count = if let Some(proj) = self.projects.get(proj_idx) {
            self.sessions_for_project(&proj.path).len()
                + self.external_sessions_for_project(&proj.path).len()
        } else {
            0
        };

        match key {
            KeyCode::Up => {
                if self.session_selected == 0 {
                    // At top of sessions → back to SectionSelect (OPT-004)
                    self.detail_focus = DetailFocus::SectionSelect;
                    self.section_cursor = SectionCursor::Sessions;
                    self.session_detail_expanded = false;
                } else {
                    self.session_selected = self.session_selected.saturating_sub(1);
                    self.session_detail_expanded = false;
                }
            }
            KeyCode::Down => {
                if session_count > 0 && self.session_selected < session_count - 1 {
                    self.session_selected += 1;
                    self.session_detail_expanded = false;
                } else {
                    // Past last session → move to browser
                    self.detail_focus = DetailFocus::Browser;
                    self.session_detail_expanded = false;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                // 90e: If on a managed session row, toggle inline brief
                if let Some(proj) = self.projects.get(proj_idx) {
                    let managed = self.sessions_for_project(&proj.path);
                    let managed_count = managed.len();

                    if self.session_selected < managed_count {
                        // Managed session — toggle inline brief (90e)
                        self.session_detail_expanded = !self.session_detail_expanded;
                    } else {
                        // External session — open conversation log viewer
                        self.session_detail_expanded = false;
                        let ext_idx = self.session_selected - managed_count;
                        let externals = self.external_sessions_for_project(&proj.path);
                        if let Some(ext) = externals.get(ext_idx) {
                            let pid = ext.pid;
                            self.ext_log_cache =
                                orrch_core::session_log::format_session_log(pid, 50);
                            self.ext_log_scroll =
                                self.ext_log_cache.lines().count().saturating_sub(1);
                            self.sub = SubView::ExternalSessionView(pid);
                        }
                    }
                }
            }
            KeyCode::Char('w') => {
                // Select tmux window for the focused session
                let windows = orrch_core::windows::list_tmux_windows();
                if let Some(win) = windows.get(self.session_selected) {
                    orrch_core::windows::select_tmux_window(win.index);
                    self.notify(format!("Selected tmux:{}", win.name));
                }
            }
            KeyCode::Char('x') => {
                // Kill selected session
                if let Some(proj) = self.projects.get(proj_idx) {
                    let sessions = self.sessions_for_project(&proj.path);
                    if let Some(s) = sessions.get(self.session_selected) {
                        let sid = s.sid.clone();
                        self.pm.kill_session(&sid);
                        self.notify(format!("Killed {sid}"));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn key_detail_devmap(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        let total = self.devmap_flat_count(proj_idx);
        match key {
            KeyCode::Up => {
                if self.devmap_selected == 0 {
                    self.detail_focus = DetailFocus::Sessions;
                } else {
                    self.devmap_selected = self.devmap_selected.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if total == 0 || self.devmap_selected >= total.saturating_sub(1) {
                    self.detail_focus = DetailFocus::Browser;
                } else {
                    self.devmap_selected += 1;
                }
            }
            KeyCode::Enter => {
                if let Some((is_phase, phase_idx, feat_idx)) =
                    self.devmap_item_at(proj_idx, self.devmap_selected)
                {
                    if is_phase {
                        // Toggle phase expansion
                        if self.devmap_phase_idx == phase_idx {
                            self.devmap_phase_idx = usize::MAX; // collapse
                        } else {
                            self.devmap_phase_idx = phase_idx; // expand
                        }
                    } else {
                        // Quick-spawn: launch develop-feature session for this feature
                        if let Some(proj) = self.projects.get(proj_idx)
                            && let Some(phase) = proj.plan_phases.get(phase_idx)
                            && let Some(feat) = phase.features.get(feat_idx)
                        {
                            self.spawn_project_idx = proj_idx;
                            self.spawn_goal_text = feat.title.clone();
                            self.spawn_goal_from_roadmap = None;
                            self.spawn_agent_idx = 0;
                            self.spawn_workforce_idx = 0;
                            self.sub = SubView::SpawnGoal;
                        }
                    }
                }
            }
            // Task 46: Reorder features with J (down) / K (up)
            KeyCode::Char('J') => {
                self.devmap_move_feature(proj_idx, orrch_core::MoveDirection::Down);
            }
            KeyCode::Char('K') => {
                self.devmap_move_feature(proj_idx, orrch_core::MoveDirection::Up);
            }
            // Task 47: Add Feature popup
            KeyCode::Char('a') => {
                if let Some((_is_phase, _phase_idx, _)) =
                    self.devmap_item_at(proj_idx, self.devmap_selected)
                {
                    // 'a' works on both phase headers and features (adds to the selected/containing phase)
                    self.add_feature_title.clear();
                    self.add_feature_desc.clear();
                    self.add_feature_field = 0;
                    self.sub = SubView::AddFeature(proj_idx);
                }
            }
            // Task 3: Mark currently selected feature as user-verified.
            KeyCode::Char('V') => {
                if let Some((is_phase, phase_idx, feat_idx)) =
                    self.devmap_item_at(proj_idx, self.devmap_selected)
                    && !is_phase
                {
                    let resolved = self.projects.get(proj_idx).and_then(|proj| {
                        let plan_file = proj.meta.plan_file.as_ref()?;
                        let plan_path = proj.path.join(plan_file);
                        let feat = proj.plan_phases.get(phase_idx)?.features.get(feat_idx)?;
                        Some((plan_path, feat.title.clone()))
                    });
                    if let Some((plan_path, title)) = resolved
                        && orrch_core::plan_parser::mark_verified_in_plan(&plan_path, &title)
                            .is_ok()
                    {
                        self.reload_project_plan(proj_idx);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Move the currently selected feature in the dev map.
    #[allow(dead_code)]
    fn devmap_move_feature(&mut self, proj_idx: usize, direction: orrch_core::MoveDirection) {
        let Some((is_phase, phase_idx, feat_idx)) =
            self.devmap_item_at(proj_idx, self.devmap_selected)
        else {
            return;
        };
        if is_phase {
            return; // can't move phase headers
        }
        let plan_path = {
            let Some(proj) = self.projects.get(proj_idx) else {
                return;
            };
            let Some(ref plan_file) = proj.meta.plan_file else {
                self.notify("No PLAN.md".into());
                return;
            };
            proj.path.join(plan_file)
        };
        match orrch_core::move_feature_in_plan(&plan_path, phase_idx, feat_idx, direction) {
            Ok(true) => {
                // Reload plan phases for this project
                self.reload_project_plan(proj_idx);
                // Adjust selection to follow the moved feature
                match direction {
                    orrch_core::MoveDirection::Up => {
                        self.devmap_selected = self.devmap_selected.saturating_sub(1);
                    }
                    orrch_core::MoveDirection::Down => {
                        self.devmap_selected += 1;
                    }
                }
            }
            Ok(false) => {
                self.notify("Cannot move".into());
            }
            Err(e) => {
                self.notify(format!("Move failed: {e}"));
            }
        }
    }

    /// Reload plan phases for a single project from disk.
    fn reload_project_plan(&mut self, proj_idx: usize) {
        let Some(proj) = self.projects.get_mut(proj_idx) else {
            return;
        };
        if let Some(ref plan_file) = proj.meta.plan_file {
            let plan_path = proj.path.join(plan_file);
            if let Ok(content) = std::fs::read_to_string(&plan_path) {
                proj.plan_phases = orrch_core::parse_plan(&content);
            }
        }
    }

    /// Handle key input in the AddFeature popup (Task 47).
    fn key_add_feature(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::ProjectDetail(proj_idx);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.add_feature_field = if self.add_feature_field == 0 { 1 } else { 0 };
            }
            KeyCode::Enter => {
                let title = self.add_feature_title.trim().to_string();
                if title.is_empty() {
                    self.notify("Title is required".into());
                    return Ok(());
                }
                let desc = self.add_feature_desc.trim().to_string();
                // Determine which phase we're in
                let phase_idx = if let Some((_is_phase, pidx, _)) =
                    self.devmap_item_at(proj_idx, self.devmap_selected)
                {
                    pidx
                } else if let Some(proj) = self.projects.get(proj_idx) {
                    // Default to last phase
                    proj.plan_phases.len().saturating_sub(1)
                } else {
                    0
                };
                let plan_path = {
                    let Some(proj) = self.projects.get(proj_idx) else {
                        self.sub = SubView::ProjectDetail(proj_idx);
                        return Ok(());
                    };
                    let Some(ref plan_file) = proj.meta.plan_file else {
                        self.notify("No PLAN.md".into());
                        self.sub = SubView::ProjectDetail(proj_idx);
                        return Ok(());
                    };
                    proj.path.join(plan_file)
                };
                match orrch_core::append_feature_to_plan(&plan_path, phase_idx, &title, &desc) {
                    Ok(true) => {
                        self.reload_project_plan(proj_idx);
                        self.notify(format!("Added: {title}"));
                    }
                    Ok(false) => {
                        self.notify("Failed to add feature".into());
                    }
                    Err(e) => {
                        self.notify(format!("Error: {e}"));
                    }
                }
                self.sub = SubView::ProjectDetail(proj_idx);
            }
            KeyCode::Backspace => match self.add_feature_field {
                0 => {
                    self.add_feature_title.pop();
                }
                _ => {
                    self.add_feature_desc.pop();
                }
            },
            KeyCode::Char(c) => match self.add_feature_field {
                0 => self.add_feature_title.push(c),
                _ => self.add_feature_desc.push(c),
            },
            _ => {}
        }
        Ok(())
    }

    /// Handle key input in the AddMcpServer form (Task 62).
    fn key_add_mcp_server(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Tab => {
                self.add_mcp_field = (self.add_mcp_field + 1) % 6;
            }
            KeyCode::BackTab => {
                self.add_mcp_field = if self.add_mcp_field == 0 {
                    5
                } else {
                    self.add_mcp_field - 1
                };
            }
            KeyCode::Enter => {
                if self.add_mcp_field == 2 {
                    // Toggle transport type
                    self.add_mcp_transport = 1 - self.add_mcp_transport;
                    return Ok(());
                }
                // Submit
                let name = self.add_mcp_name.trim().to_string();
                if name.is_empty() {
                    self.notify("Server name is required".into());
                    return Ok(());
                }
                let description = self.add_mcp_desc.trim().to_string();
                let transport = if self.add_mcp_transport == 0 {
                    orrch_library::McpTransport::Stdio {
                        command: self.add_mcp_command.trim().to_string(),
                        args: self
                            .add_mcp_args
                            .split_whitespace()
                            .map(|s| s.to_string())
                            .collect(),
                        env: std::collections::HashMap::new(),
                    }
                } else {
                    orrch_library::McpTransport::Sse {
                        url: self.add_mcp_command.trim().to_string(),
                    }
                };
                let assigned_roles: Vec<String> = self
                    .add_mcp_roles
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();

                let entry = orrch_library::McpServerEntry {
                    name: name.clone(),
                    description,
                    transport,
                    enabled: true,
                    assigned_roles,
                    notes: String::new(),
                    path: std::path::PathBuf::new(),
                };

                let mcp_dir = self.projects_dir.join("orrchestrator/library/mcp_servers");
                match orrch_library::save_mcp_server(&mcp_dir, &entry) {
                    Ok(_) => {
                        // Reload MCP servers
                        self.library_mcp_servers = orrch_library::load_mcp_servers(&mcp_dir);
                        self.notify(format!("Added MCP server: {name}"));
                    }
                    Err(e) => {
                        self.notify(format!("Failed: {e}"));
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                match self.add_mcp_field {
                    0 => {
                        self.add_mcp_name.pop();
                    }
                    1 => {
                        self.add_mcp_desc.pop();
                    }
                    2 => {} // transport is a toggle
                    3 => {
                        self.add_mcp_command.pop();
                    }
                    4 => {
                        self.add_mcp_args.pop();
                    }
                    5 => {
                        self.add_mcp_roles.pop();
                    }
                    _ => {}
                }
            }
            KeyCode::Char(c) => {
                if self.add_mcp_field == 2 {
                    // Transport: s=stdio, e=sse
                    match c {
                        's' | 'S' => self.add_mcp_transport = 0,
                        'e' | 'E' => self.add_mcp_transport = 1,
                        _ => {}
                    }
                } else {
                    match self.add_mcp_field {
                        0 => self.add_mcp_name.push(c),
                        1 => self.add_mcp_desc.push(c),
                        3 => self.add_mcp_command.push(c),
                        4 => self.add_mcp_args.push(c),
                        5 => self.add_mcp_roles.push(c),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ─── Rename handlers (94a / 94b) ─────────────────────────────────────

    /// 94a / OPT-014: Inline rename for a workforce/library file.
    ///
    /// Works for any tab returned by `wf_items_for_tab()`:
    /// Workflows, Teams, Agents, Skills, Tools, McpServers, Profiles, Harnesses.
    ///
    /// Cross-reference updates:
    /// - **Agents tab**: after a successful rename we also (a) rewrite the
    ///   `name:` YAML frontmatter field in the new file and (b) rewrite any
    ///   `Agent Profile` column references in workforce markdown files. This is
    ///   best-effort string replacement on the pipe-delimited table — works for
    ///   the current standard schema, may miss custom formats.
    /// - **Workflows tab**: the internal `name:` frontmatter field is rewritten
    ///   to match the new filename (as a Title Case conversion).
    /// - **Other tabs (Skills / Tools / Profiles / Teams / McpServers /
    ///   Harnesses)**: filesystem rename only. References to these by name
    ///   from outside (e.g. "see library/skills/xyz" in free-form markdown)
    ///   are NOT updated; those are out of OPT-014 scope.
    fn key_rename_workforce(&mut self, key: KeyCode, item_idx: usize) -> Result<()> {
        match key {
            KeyCode::Enter => {
                let new_name = self.rename_buffer.trim().to_string();
                if !new_name.is_empty() {
                    let items = self.wf_items_for_tab();
                    let current_tab = self.workforce_tab;
                    if let Some((old_display_name, old_path)) = items.get(item_idx).cloned() {
                        let dir = old_path.parent().unwrap_or(std::path::Path::new("."));
                        // Always use .md extension
                        let new_filename = if new_name.ends_with(".md") {
                            new_name.clone()
                        } else {
                            format!("{new_name}.md")
                        };
                        let new_path = dir.join(&new_filename);
                        if new_path == old_path {
                            self.notify("Name unchanged".into());
                        } else if new_path.exists() {
                            self.notify(format!("File already exists: {new_filename}"));
                        } else {
                            match std::fs::rename(&old_path, &new_path) {
                                Ok(()) => {
                                    self.notify(format!("Renamed to {new_filename}"));

                                    // OPT-014: propagate known cross-references for Agents and Workflows.
                                    // Convert the new stem (e.g. "project_manager") into a display
                                    // name ("Project Manager") for the `name:` field.
                                    let new_stem = new_filename.trim_end_matches(".md").to_string();
                                    let new_display = title_case_from_stem(&new_stem);

                                    if current_tab == WorkforceTab::Agents {
                                        if let Err(e) = update_agent_cross_references(
                                            &new_path,
                                            &old_display_name,
                                            &new_display,
                                            &self.projects_dir,
                                        ) {
                                            self.notify(format!(
                                                "Rename OK; cross-ref update warning: {e}"
                                            ));
                                        }
                                    } else if current_tab == WorkforceTab::Workflows {
                                        // Best-effort: update the internal `name:` frontmatter
                                        // so the workforce header matches the filename.
                                        let _ = update_frontmatter_name(&new_path, &new_display);
                                    }

                                    self.reload_all_library_data();
                                    // Keep selection at same index
                                    self.wf_selected = item_idx
                                        .min(self.wf_items_for_tab().len().saturating_sub(1));
                                }
                                Err(e) => self.notify(format!("Rename failed: {e}")),
                            }
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.rename_buffer.pop();
            }
            KeyCode::Char(c) => {
                self.rename_buffer.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// 94b: Inline rename for an idea file in Design > Intentions.
    fn key_rename_idea(&mut self, key: KeyCode, item_idx: usize) -> Result<()> {
        match key {
            KeyCode::Enter => {
                let new_title = self.rename_buffer.trim().to_string();
                if !new_title.is_empty()
                    && let Some(idea) = self.ideas.get(item_idx).cloned()
                {
                    let dir = idea.path.parent().unwrap_or(std::path::Path::new("."));
                    // Slugify: lowercase, spaces→dashes, strip non-alnum-dash
                    let slug: String = new_title
                        .to_lowercase()
                        .chars()
                        .map(|c| if c == ' ' { '-' } else { c })
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                        .collect();
                    let new_filename = format!("{slug}.md");
                    let new_path = dir.join(&new_filename);
                    if new_path == idea.path {
                        self.notify("Name unchanged".into());
                    } else if new_path.exists() {
                        self.notify(format!("File already exists: {new_filename}"));
                    } else {
                        match std::fs::rename(&idea.path, &new_path) {
                            Ok(()) => {
                                self.notify(format!("Renamed to {new_filename}"));
                                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                                self.ideas = orrch_core::vault::load_ideas(&vault);
                                self.idea_selected =
                                    item_idx.min(self.ideas.len().saturating_sub(1));
                            }
                            Err(e) => self.notify(format!("Rename failed: {e}")),
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.rename_buffer.pop();
            }
            KeyCode::Char(c) => {
                self.rename_buffer.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// 94c: Rename a project directory from Oversee main list.
    fn key_rename_project(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        match key {
            KeyCode::Enter => {
                let new_name = self.rename_buffer.trim().to_string();
                if !new_name.is_empty()
                    && let Some(proj) = self.projects.get(proj_idx)
                {
                    let old_path = proj.path.clone();
                    let new_path = old_path.parent().map(|p| p.join(&new_name));
                    if let Some(new_path) = new_path {
                        if new_path.exists() {
                            self.notify(format!("Directory already exists: {new_name}"));
                        } else {
                            match std::fs::rename(&old_path, &new_path) {
                                Ok(()) => {
                                    self.notify(format!("Renamed to {new_name}"));
                                    self.reload_projects();
                                }
                                Err(e) => self.notify(format!("Rename failed: {e}")),
                            }
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.rename_buffer.pop();
            }
            KeyCode::Char(c) => {
                self.rename_buffer.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// 94d: Rename a plan feature inline.
    fn key_rename_plan_feature(
        &mut self,
        key: KeyCode,
        phase_idx: usize,
        feat_idx: usize,
    ) -> Result<()> {
        match key {
            KeyCode::Enter => {
                let new_title = self.rename_buffer.trim().to_string();
                if !new_title.is_empty() {
                    let proj_idx = self.plans_current_project_idx();
                    if let Some(idx) = proj_idx {
                        let plan_info = self.projects.get(idx).and_then(|proj| {
                            let plan_path = proj
                                .path
                                .join(proj.meta.plan_file.as_deref().unwrap_or("PLAN.md"));
                            let old_title = proj
                                .plan_phases
                                .get(phase_idx)?
                                .features
                                .get(feat_idx)
                                .map(|f| f.title.clone())?;
                            Some((plan_path, old_title))
                        });
                        if let Some((plan_path, old_title)) = plan_info {
                            match orrch_core::rename_feature_in_plan(
                                &plan_path, &old_title, &new_title,
                            ) {
                                Ok(_) => {
                                    self.notify(format!("Renamed to {new_title}"));
                                    self.plans_reload_project(Some(idx));
                                }
                                Err(e) => self.notify(format!("Rename failed: {e}")),
                            }
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.rename_buffer.pop();
            }
            KeyCode::Char(c) => {
                self.rename_buffer.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// OPT-014: Inline rename for a filesystem entry in the Oversee file tree.
    ///
    /// Cross-reference note: this is a raw filesystem rename. Files referenced
    /// by absolute/relative path elsewhere (e.g. from PLAN.md, workforce
    /// markdown, or session logs) will NOT be updated. That kind of
    /// refactor-rename would require project-wide grep/rewrite — out of scope
    /// for OPT-014. For known entity types with structured references
    /// (agents → workforces), see key_rename_workforce + the agent-tab branch
    /// in rename_agent_references.
    fn key_rename_file(&mut self, key: KeyCode, proj_idx: usize, tree_idx: usize) -> Result<()> {
        match key {
            KeyCode::Enter => {
                let new_name = self.rename_buffer.trim().to_string();
                if !new_name.is_empty() {
                    // Rebuild the tree to resolve tree_idx → old path (tree is stateful).
                    let nodes = self.build_tree(proj_idx);
                    if let Some(node) = nodes.get(tree_idx) {
                        let old_path = node.path.clone();
                        let parent = old_path.parent().unwrap_or(std::path::Path::new("."));
                        let new_path = parent.join(&new_name);
                        if new_path == old_path {
                            self.notify("Name unchanged".into());
                        } else if new_path.exists() {
                            self.notify(format!("Path already exists: {new_name}"));
                        } else {
                            match std::fs::rename(&old_path, &new_path) {
                                Ok(()) => {
                                    self.notify(format!("Renamed to {new_name}"));
                                    // Invalidate cached tree for this project so the next
                                    // render refreshes; also reload projects if we just
                                    // renamed something at depth 0 that impacts metadata.
                                    self.tree_cache.remove(&proj_idx);
                                }
                                Err(e) => self.notify(format!("Rename failed: {e}")),
                            }
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.rename_buffer.pop();
            }
            KeyCode::Char(c) => {
                self.rename_buffer.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// 108: Confirm rollback of the selected release tag.
    fn key_confirm_rollback(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let tag = self.rename_buffer.clone();
                let dir = self.projects_dir.join("orrchestrator");
                match orrch_core::release::rollback_release(&dir, &tag) {
                    Ok(advisory) => {
                        // Invalidate cached history so the next render picks up the deletion.
                        self.release_history = None;
                        self.rollback_advisory = Some(advisory.clone());
                        self.notify(format!("Tag '{tag}' deleted — see advisory below"));
                    }
                    Err(e) => self.notify(format!("Rollback failed: {e}")),
                }
                self.sub = SubView::List;
            }
            _ => {
                self.sub = SubView::List;
            }
        }
        Ok(())
    }

    /// Count the total number of visible items in the dev map flat list.
    pub fn devmap_flat_count(&self, proj_idx: usize) -> usize {
        let Some(proj) = self.projects.get(proj_idx) else {
            return 0;
        };
        let mut count = 0;
        for (i, phase) in proj.plan_phases.iter().enumerate() {
            count += 1; // phase header
            if self.devmap_phase_idx == i {
                count += phase.features.len();
            }
        }
        count
    }

    /// Given a flat index, return (is_phase_header, phase_index, feature_index_within_phase).
    /// For phase headers, feature_index is 0 (unused).
    fn devmap_item_at(&self, proj_idx: usize, flat_idx: usize) -> Option<(bool, usize, usize)> {
        let Some(proj) = self.projects.get(proj_idx) else {
            return None;
        };
        let mut pos = 0;
        for (i, phase) in proj.plan_phases.iter().enumerate() {
            if pos == flat_idx {
                return Some((true, i, 0));
            }
            pos += 1;
            if self.devmap_phase_idx == i {
                if flat_idx < pos + phase.features.len() {
                    let feat_idx = flat_idx - pos;
                    return Some((false, i, feat_idx));
                }
                pos += phase.features.len();
            }
        }
        None
    }

    fn key_browser_in_detail(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Up => {
                if self.browser_in_child {
                    self.browser_child_selected = self.browser_child_selected.saturating_sub(1);
                } else {
                    self.browser_parent_selected = self.browser_parent_selected.saturating_sub(1);
                    self.browser_refresh_child();
                }
                self.browser_refresh_preview();
            }
            KeyCode::Down => {
                if self.browser_in_child {
                    if !self.browser_child_entries.is_empty()
                        && self.browser_child_selected < self.browser_child_entries.len() - 1
                    {
                        self.browser_child_selected += 1;
                    }
                } else {
                    if !self.browser_parent_entries.is_empty()
                        && self.browser_parent_selected < self.browser_parent_entries.len() - 1
                    {
                        self.browser_parent_selected += 1;
                        self.browser_refresh_child();
                    }
                }
                self.browser_refresh_preview();
            }
            KeyCode::Right => {
                if self.browser_in_child {
                    // Navigate into the selected child directory
                    if let Some(entry) = self
                        .browser_child_entries
                        .get(self.browser_child_selected)
                        .cloned()
                        && entry.is_dir
                    {
                        self.browser_path = entry.path;
                        self.browser_parent_entries =
                            orrch_core::list_directory(&self.browser_path);
                        self.browser_parent_selected = 0;
                        self.browser_in_child = false;
                        self.browser_refresh_child();
                        self.browser_refresh_preview();
                    }
                } else if !self.browser_child_entries.is_empty() {
                    // Move focus to child column
                    self.browser_in_child = true;
                    self.browser_refresh_preview();
                }
            }
            KeyCode::Left => {
                if self.browser_in_child {
                    // Move focus back to parent column
                    self.browser_in_child = false;
                    self.browser_refresh_preview();
                } else {
                    // Navigate up one directory (if not at root)
                    if self.browser_path != self.browser_root
                        && let Some(parent) = self.browser_path.parent()
                    {
                        self.browser_path = parent.to_path_buf();
                        self.browser_parent_entries =
                            orrch_core::list_directory(&self.browser_path);
                        self.browser_parent_selected = 0;
                        self.browser_in_child = false;
                        self.browser_refresh_child();
                        self.browser_refresh_preview();
                    }
                }
            }
            KeyCode::Enter => {
                // Open file in editor (only for editable files)
                let entry = if self.browser_in_child {
                    self.browser_child_entries
                        .get(self.browser_child_selected)
                        .cloned()
                } else {
                    self.browser_parent_entries
                        .get(self.browser_parent_selected)
                        .cloned()
                };
                if let Some(entry) = entry {
                    if entry.is_editable {
                        // Open file in nvim directly
                        let kind = VimKind::ProjectFeedback(proj_idx);
                        let title = self.vim_title(&kind);
                        self.vim_request = Some(VimRequest {
                            file: entry.path.clone(),
                            kind,
                            title,
                        });
                    } else if entry.is_dir {
                        // Enter on a dir = navigate into it
                        self.browser_path = entry.path;
                        self.browser_parent_entries =
                            orrch_core::list_directory(&self.browser_path);
                        self.browser_parent_selected = 0;
                        self.browser_in_child = false;
                        self.browser_refresh_child();
                        self.browser_refresh_preview();
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn key_session_focus(&mut self, key: KeyCode) -> Result<()> {
        if key == KeyCode::Esc {
            // Return to project detail if we came from one, otherwise list
            // Check if any project detail was active before by looking at session's project
            if let SubView::SessionFocus(idx) = self.sub
                && let Some(session) = self.pm.sessions().get(idx)
            {
                let proj_path = session.project_dir.clone();
                if let Some(pidx) = self.projects.iter().position(|p| p.path == proj_path) {
                    self.sub = SubView::ProjectDetail(pidx);
                    self.detail_focus = DetailFocus::Sessions;
                    return Ok(());
                }
            }
            self.sub = SubView::List;
            return Ok(());
        }
        if let SubView::SessionFocus(idx) = self.sub {
            let sid = self.pm.sessions().get(idx).map(|s| s.sid.clone());
            if let Some(sid) = sid {
                let data = match key {
                    KeyCode::Enter => b"\r".to_vec(),
                    KeyCode::Backspace => vec![0x7f],
                    KeyCode::Tab => b"\t".to_vec(),
                    KeyCode::Char(c) => c.to_string().into_bytes(),
                    _ => return Ok(()),
                };
                let _ = self.pm.write_to_session(&sid, &data);
            }
        }
        Ok(())
    }

    fn key_external_session_view(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => {
                if let SubView::ExternalSessionView(pid) = self.sub {
                    for ext in self.pm.external_sessions() {
                        if ext.pid == pid
                            && let Some(pidx) = self.projects.iter().position(|p| {
                                ext.project_dir == p.path.to_string_lossy().as_ref()
                                    || ext
                                        .project_dir
                                        .starts_with(p.path.to_string_lossy().as_ref())
                            })
                        {
                            self.sub = SubView::ProjectDetail(pidx);
                            self.detail_focus = DetailFocus::Sessions;
                            return Ok(());
                        }
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Char('r') => {
                if let SubView::ExternalSessionView(pid) = self.sub {
                    self.ext_log_cache = orrch_core::session_log::format_session_log(pid, 50);
                    self.notify("Log refreshed".into());
                }
            }
            KeyCode::Up => {
                self.ext_log_scroll = self.ext_log_scroll.saturating_sub(1);
            }
            KeyCode::Down => {
                let total = self.ext_log_cache.lines().count();
                if self.ext_log_scroll < total {
                    self.ext_log_scroll += 1;
                }
            }
            KeyCode::Home => self.ext_log_scroll = 0,
            KeyCode::End => {
                self.ext_log_scroll = self.ext_log_cache.lines().count();
            }
            _ => {}
        }
        Ok(())
    }

    fn key_spawn_goal(&mut self, key: KeyCode, modifiers: KeyModifiers) -> Result<()> {
        // Ctrl+C: copy goal text, Ctrl+V: paste into goal
        if modifiers.contains(KeyModifiers::CONTROL) {
            match key {
                KeyCode::Char('c') => {
                    crate::editor::clipboard_set(&self.spawn_goal_text);
                    return Ok(());
                }
                KeyCode::Char('v') => {
                    if let Some(text) = crate::editor::clipboard_get() {
                        self.spawn_goal_from_roadmap = None;
                        // Single-line input: replace newlines with spaces
                        self.spawn_goal_text
                            .push_str(&text.replace('\n', " ").replace('\r', ""));
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Enter => {
                self.spawn_workforce_idx = 0;
                if self.loaded_workforces.is_empty() {
                    // No workforces on disk — skip to agent selection
                    self.spawn_agent_idx = 0;
                    self.sub = SubView::SpawnAgent;
                } else {
                    self.sub = SubView::SpawnWorkforce;
                }
            }
            KeyCode::Tab => {
                if let Some(proj) = self.projects.get(self.spawn_project_idx) {
                    let open_count = proj.open_count();
                    if open_count > 0 {
                        let next = match self.spawn_goal_from_roadmap {
                            Some(i) if i + 1 < open_count => Some(i + 1),
                            Some(_) => None,
                            None => Some(0),
                        };
                        self.spawn_goal_from_roadmap = next;
                        if let Some(idx) = next {
                            let open = proj.open_roadmap_items();
                            if let Some(item) = open.get(idx) {
                                self.spawn_goal_text = item.title.clone();
                            }
                        } else {
                            self.spawn_goal_text.clear();
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                self.spawn_goal_from_roadmap = None;
                self.spawn_goal_text.pop();
            }
            KeyCode::Char(c) => {
                self.spawn_goal_from_roadmap = None;
                self.spawn_goal_text.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    fn key_spawn_workforce(&mut self, key: KeyCode) -> Result<()> {
        let count = 1 + self.loaded_workforces.len(); // 0 = no workforce, 1+ = workforces
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Tab | KeyCode::Down => {
                self.spawn_workforce_idx = (self.spawn_workforce_idx + 1) % count;
            }
            KeyCode::Up => {
                self.spawn_workforce_idx = (self.spawn_workforce_idx + count - 1) % count;
            }
            KeyCode::Enter => {
                // If a workforce is selected, pre-select Hypervisor agent
                if self.spawn_workforce_idx > 0 {
                    self.spawn_agent_idx = self
                        .agent_profiles
                        .iter()
                        .position(|p| p.name == "Hypervisor")
                        .map(|i| i + 1) // +1 because 0 = no agent
                        .unwrap_or(0);
                } else {
                    self.spawn_agent_idx = 0;
                }
                self.sub = SubView::SpawnAgent;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_spawn_agent(&mut self, key: KeyCode) -> Result<()> {
        let count = 1 + self.agent_profiles.len(); // 0 = no agent, 1+ = profiles
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Tab | KeyCode::Down => {
                self.spawn_agent_idx = (self.spawn_agent_idx + 1) % count;
            }
            KeyCode::Up => {
                self.spawn_agent_idx = (self.spawn_agent_idx + count - 1) % count;
            }
            KeyCode::Enter => {
                self.spawn_backend = BackendKind::Claude;
                self.sub = SubView::SpawnBackend;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_spawn_backend(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Tab => {
                // Cycle through CLI backends
                let cli = BackendKind::cli_backends();
                let cur_idx = cli
                    .iter()
                    .position(|b| *b == self.spawn_backend)
                    .unwrap_or(0);
                self.spawn_backend = cli[(cur_idx + 1) % cli.len()];
            }
            KeyCode::Enter => {
                self.spawn_engine_idx = 0;
                self.sub = SubView::SpawnEngine;
            }
            _ => {}
        }
        Ok(())
    }

    /// ENG-005/006: the engines the user may pick right now, in picker order.
    /// Filtered by `engine_selectable` (closed provider valve hides Cloud/Gateway
    /// engines; `location: local` engines are never gated). Cloud engines come
    /// first (the always-available case), then Gateway/Local.
    ///
    /// HWF fit gating for local engines is a TODO (ENG-004/LHS-002): the target
    /// machine isn't known until SpawnHost, so for now all valve-passing local
    /// engines are shown. This does not block the picker.
    pub fn selectable_engines(&self) -> Vec<&orrch_library::ModelEntry> {
        let mut cloud = Vec::new();
        let mut other = Vec::new();
        for m in &self.library_models {
            if !orrch_core::engine_selectable(m, &self.valve_store) {
                continue;
            }
            if m.location == orrch_library::EngineLocation::Cloud {
                cloud.push(m);
            } else {
                other.push(m);
            }
        }
        cloud.extend(other);
        cloud
    }

    /// ENG-006: id of the currently-picked engine, or `None` for index 0
    /// ("(default — resolver)"). Index 1+ maps into `selectable_engines()`.
    fn picked_engine_id(&self) -> Option<String> {
        if self.spawn_engine_idx == 0 {
            return None;
        }
        self.selectable_engines()
            .get(self.spawn_engine_idx - 1)
            .map(|m| m.name.clone())
    }

    fn key_spawn_engine(&mut self, key: KeyCode) -> Result<()> {
        let count = 1 + self.selectable_engines().len(); // index 0 = resolver default
        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Tab | KeyCode::Down => {
                self.spawn_engine_idx = (self.spawn_engine_idx + 1) % count;
            }
            KeyCode::Up => {
                self.spawn_engine_idx = (self.spawn_engine_idx + count - 1) % count;
            }
            KeyCode::Enter => {
                self.spawn_host_idx = 0;
                self.sub = SubView::SpawnHost;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_spawn_host(&mut self, key: KeyCode) -> Result<()> {
        // Host list: [0] = local, [1..] = remote_hosts (non-local only)
        let remote_hosts: Vec<&orrch_core::remote::RemoteHost> =
            self.remote_hosts.iter().filter(|h| !h.is_local).collect();
        let host_count = 1 + remote_hosts.len(); // local + remotes

        match key {
            KeyCode::Esc => self.sub = SubView::List,
            KeyCode::Tab | KeyCode::Down => {
                self.spawn_host_idx = (self.spawn_host_idx + 1) % host_count;
            }
            KeyCode::Up => {
                self.spawn_host_idx = (self.spawn_host_idx + host_count - 1) % host_count;
            }
            KeyCode::Enter => {
                let proj = match self.projects.get(self.spawn_project_idx) {
                    Some(p) => (p.path.clone(), p.name.clone()),
                    None => {
                        self.sub = SubView::List;
                        return Ok(());
                    }
                };
                {
                    let (path, proj_name) = proj;
                    let backend = self.spawn_backend;
                    let raw_goal = if self.spawn_goal_text.is_empty() {
                        CONTINUE_DEV_PROMPT.to_string()
                    } else {
                        self.spawn_goal_text.clone()
                    };

                    let goal = if self.spawn_workforce_idx > 0 {
                        // Deterministic workflow dispatch: hand the spawned session
                        // the `run-workforce` skill text itself, read from
                        // orrchestrator's own library and expanded here. Nothing
                        // is installed into ~/.claude; only sessions orrchestrator
                        // spawns ever see this workflow.
                        let wf_name = self
                            .loaded_workforces
                            .get(self.spawn_workforce_idx - 1)
                            .map(|w| w.name.clone())
                            .unwrap_or_else(|| "general_software_development".to_string());
                        if self.spawn_host_idx == 0 {
                            expand_dispatch_skill("run-workforce", &format!("{wf_name} :: {raw_goal}"))
                        } else {
                            // Remote spawns pass the goal through a second shell
                            // layer (agent/orrch-agent.sh) that does not quote it.
                            // Never send multi-line skill text down that path.
                            format!("Run the {wf_name} workforce for this goal: {raw_goal}")
                        }
                    } else if self.spawn_agent_idx > 0 {
                        // Agent-only path (existing behavior)
                        if let Some(profile) = self.agent_profiles.get(self.spawn_agent_idx - 1) {
                            profile.as_preamble(&raw_goal)
                        } else {
                            raw_goal
                        }
                    } else {
                        raw_goal
                    };

                    // ENG-006: resolve the engine through the four precedence
                    // layers (session pick > agent role > project default >
                    // global default > builtin fallback). `None` resolved entry
                    // → today's behavior (harness default endpoint).
                    let resolved = self.resolve_spawn_engine(&path);

                    if self.spawn_host_idx == 0 {
                        // Local spawn
                        let _ = self.spawn_session_with_engine(
                            &path,
                            backend,
                            resolved.as_ref(),
                            Some(&goal),
                        );
                    } else {
                        // Remote spawn
                        if let Some(host) = remote_hosts.get(self.spawn_host_idx - 1) {
                            let host = (*host).clone();
                            let host_name = host.name.clone();
                            let backend_label = backend.label().to_string();
                            let flags: Vec<String> = match backend {
                                BackendKind::Claude => {
                                    vec!["--dangerously-skip-permissions".into()]
                                }
                                BackendKind::Codex => {
                                    vec!["--dangerously-bypass-approvals-and-sandbox".into()]
                                }
                                _ => Vec::new(),
                            };
                            let goal2 = goal.clone();
                            let proj_name2 = proj_name.clone();
                            tokio::spawn(async move {
                                let _ = orrch_core::remote::spawn_remote_session(
                                    &host,
                                    &proj_name2,
                                    &backend_label,
                                    &goal2,
                                    &flags,
                                )
                                .await;
                            });
                            // ENG-006: remote env injection happens on the
                            // remote spawn side later; for now we surface the
                            // resolved engine so the pick isn't silently dropped.
                            let eng_note = resolved
                                .as_ref()
                                .map(|m| format!(" [engine: {}]", m.name))
                                .unwrap_or_default();
                            self.notify(format!("Spawning on {host_name}...{eng_note}"));
                        }
                    }
                }
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }

    // ─── Action Menu ─────────────────────────────────────────────

    fn open_action_menu(&mut self) {
        let mut items = Vec::new();
        let saved_sub = self.sub.clone();

        match (&self.panel, &self.sub) {
            (Panel::Oversee, SubView::List) => {
                // Project-specific actions only if a real project is selected
                // (cursor on a section header → no project, hide them so users
                // don't pick a "Cycle scope" that silently no-ops).
                let pidx = self.selected_project_index();
                if pidx.is_some() {
                    items.push(ActionItem {
                        key: 'n',
                        label: "Spawn session".into(),
                        action: ActionKind::SpawnSession,
                    });
                    items.push(ActionItem {
                        key: 'N',
                        label: "Spawn all open roadmap items".into(),
                        action: ActionKind::SpawnAll,
                    });
                    items.push(ActionItem {
                        key: 'L',
                        label: "Start loop (continuous workflow)".into(),
                        action: ActionKind::StartLoop,
                    });
                    items.push(ActionItem {
                        key: 't',
                        label: "Cycle color tag".into(),
                        action: ActionKind::CycleTag,
                    });
                    items.push(ActionItem {
                        key: 'S',
                        label: "Cycle scope".into(),
                        action: ActionKind::CycleScope,
                    });
                    items.push(ActionItem {
                        key: 's',
                        label: "Toggle hot/cold".into(),
                        action: ActionKind::CycleTemp,
                    });
                    items.push(ActionItem {
                        key: 'i',
                        label: "Toggle ignored".into(),
                        action: ActionKind::IgnoreProject,
                    });
                    items.push(ActionItem {
                        key: 'l',
                        label: "Cycle lifecycle stage".into(),
                        action: ActionKind::CycleLifecycle,
                    });
                    items.push(ActionItem {
                        key: 'D',
                        label: "Deprecate project".into(),
                        action: ActionKind::DeprecateProject,
                    });
                    items.push(ActionItem {
                        key: 'C',
                        label: "Mark complete (v1)".into(),
                        action: ActionKind::CompleteProject,
                    });
                    items.push(ActionItem {
                        key: 'g',
                        label: "Git commit+push (Claude)".into(),
                        action: ActionKind::GitCommit,
                    });
                    if let Some(idx) = pidx {
                        items.push(ActionItem {
                            key: 'I',
                            label: "Integrate inbox → plan".into(),
                            action: ActionKind::IntegrateInbox(idx),
                        });
                    }
                }
                // Always-available global actions
                items.push(ActionItem {
                    key: 'P',
                    label: "Create new project".into(),
                    action: ActionKind::NewProject,
                });
                items.push(ActionItem {
                    key: 'f',
                    label: "Write feedback".into(),
                    action: ActionKind::WriteFeedback,
                });
                items.push(ActionItem {
                    key: 'r',
                    label: "Reload project list".into(),
                    action: ActionKind::ReloadProjects,
                });
                items.push(ActionItem {
                    key: 'G',
                    label: "Git commit ALL projects".into(),
                    action: ActionKind::GitCommitAll,
                });
                // ENG-006: global default engine — the `global_default` layer
                // the resolver reads. Cycles library engines + "(none)".
                let cur_engine = orrch_core::Config::load()
                    .default_engine
                    .unwrap_or_else(|| "(none)".to_string());
                items.push(ActionItem {
                    key: 'E',
                    label: format!("Default engine: {cur_engine}"),
                    action: ActionKind::CycleDefaultEngine,
                });
            }
            (_, SubView::ProjectDetail(idx)) => {
                let idx = *idx;
                items.push(ActionItem {
                    key: 'n',
                    label: "Spawn session".into(),
                    action: ActionKind::SpawnSession,
                });
                items.push(ActionItem {
                    key: 'f',
                    label: "Write project feedback".into(),
                    action: ActionKind::WriteProjectFeedback(idx),
                });
                items.push(ActionItem {
                    key: 'm',
                    label: "Append to master plan".into(),
                    action: ActionKind::MasterPlanAppend(idx),
                });
                items.push(ActionItem {
                    key: 'S',
                    label: "Cycle scope".into(),
                    action: ActionKind::CycleScope,
                });
                items.push(ActionItem {
                    key: 't',
                    label: "Cycle color tag".into(),
                    action: ActionKind::CycleTag,
                });
                items.push(ActionItem {
                    key: 'g',
                    label: "Git commit+push (Claude)".into(),
                    action: ActionKind::GitCommit,
                });
                items.push(ActionItem {
                    key: 'I',
                    label: "Integrate inbox → plan".into(),
                    action: ActionKind::IntegrateInbox(idx),
                });
            }
            (Panel::Design, SubView::List) => {
                if let Some(item) = self.feedback_items.get(self.feedback_selected) {
                    let fname = item.filename.clone();
                    if item.status == FeedbackStatus::Draft {
                        items.push(ActionItem {
                            key: 's',
                            label: "Submit feedback".into(),
                            action: ActionKind::SubmitFeedback(fname.clone()),
                        });
                        items.push(ActionItem {
                            key: 'r',
                            label: "Resume editing".into(),
                            action: ActionKind::ResumeFeedback(fname),
                        });
                    }
                    items.push(ActionItem {
                        key: 'd',
                        label: "Delete feedback".into(),
                        action: ActionKind::DeleteFeedback(self.feedback_selected),
                    });
                }
                items.push(ActionItem {
                    key: 'f',
                    label: "Write new feedback".into(),
                    action: ActionKind::WriteFeedback,
                });
            }
            _ => {}
        }

        if !items.is_empty() {
            self.action_items = items;
            self.action_selected = 0;
            self.action_return_sub = Some(Box::new(saved_sub));
            self.sub = SubView::ActionMenu;
        }
    }

    fn key_action_menu(&mut self, key: KeyCode) -> Result<()> {
        match key {
            // OPT-004: Left and Esc both exit the action menu. Up at top also
            // exits so the user never gets trapped pressing vertical keys.
            KeyCode::Esc | KeyCode::Left => {
                if let Some(prev) = self.action_return_sub.take() {
                    self.sub = *prev;
                } else {
                    self.sub = SubView::List;
                }
            }
            KeyCode::Up => {
                if self.action_selected == 0 {
                    // OPT-004: Up at top → exit menu
                    if let Some(prev) = self.action_return_sub.take() {
                        self.sub = *prev;
                    } else {
                        self.sub = SubView::List;
                    }
                } else {
                    self.action_selected -= 1;
                }
            }
            KeyCode::Down => {
                if self.action_selected + 1 < self.action_items.len() {
                    self.action_selected += 1;
                }
            }
            KeyCode::Enter => {
                if let Some(item) = self.action_items.get(self.action_selected) {
                    let action = item.action.clone();
                    // Return to previous view first
                    if let Some(prev) = self.action_return_sub.take() {
                        self.sub = *prev;
                    } else {
                        self.sub = SubView::List;
                    }
                    self.execute_action(action)?;
                }
            }
            KeyCode::Char(c) => {
                // Accelerator key — find matching action
                if let Some(item) = self.action_items.iter().find(|i| i.key == c) {
                    let action = item.action.clone();
                    if let Some(prev) = self.action_return_sub.take() {
                        self.sub = *prev;
                    } else {
                        self.sub = SubView::List;
                    }
                    self.execute_action(action)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn execute_action(&mut self, action: ActionKind) -> Result<()> {
        // Pre-extract project index to avoid borrow conflicts
        let pidx = self.selected_project_index();

        match action {
            ActionKind::SpawnSession => {
                self.spawn_project_idx = pidx.unwrap_or(0);
                self.spawn_goal_text.clear();
                self.spawn_goal_from_roadmap = None;
                self.spawn_agent_idx = 0;
                self.spawn_workforce_idx = 0;
                self.sub = SubView::SpawnGoal;
            }
            ActionKind::SpawnAll => {
                if let Some(pidx) = pidx {
                    let (items, path, name) = {
                        let proj = &self.projects[pidx];
                        (
                            proj.open_roadmap_items()
                                .iter()
                                .map(|i| i.title.clone())
                                .collect::<Vec<_>>(),
                            proj.path.clone(),
                            proj.name.clone(),
                        )
                    };
                    let count = items.len();
                    let mut spawned = 0;
                    for goal in items {
                        if self
                            .spawn_session(&path, BackendKind::Claude, Some(&goal))
                            .is_ok()
                        {
                            spawned += 1;
                        }
                    }
                    self.notify(format!("{name}: {spawned}/{count} pipelines"));
                }
            }
            ActionKind::StartLoop => {
                if let Some(pidx) = pidx {
                    let proj = &self.projects[pidx];
                    // First-cut: register a single-workflow loop using the
                    // general_software_development workforce. Future iterations
                    // open a workflow-picker overlay first; for now this is the
                    // "one-tap toggle" behavior described in overhaul point 9.
                    let schedule = orrch_core::LoopSchedule::new(
                        format!("{} continuous dev", proj.name),
                        proj.path.clone(),
                        vec!["general_software_development".to_string()],
                    );
                    let id = schedule.id.clone();
                    match orrch_core::upsert_loop(&self.projects_dir, schedule) {
                        Ok(loops) => {
                            self.loop_schedules = loops;
                            // Auto-enable the freshly-created loop.
                            let _ = orrch_core::toggle_loop(&self.projects_dir, &id);
                            self.loop_schedules = orrch_core::load_loops(&self.projects_dir);
                            self.notify(format!("Loop registered for {}", proj.name));
                        }
                        Err(e) => self.notify(format!("Loop save failed: {e}")),
                    }
                }
            }
            ActionKind::NewProject => {
                self.new_project_name.clear();
                self.new_project_scope = orrch_core::Scope::Private;
                self.new_project_temp = Temperature::Hot;
                self.new_project_error = None;
                self.sub = SubView::NewProjectName;
            }
            ActionKind::WriteFeedback => {
                self.request_vim(VimKind::GlobalFeedback);
            }
            ActionKind::WriteProjectFeedback(idx) => {
                self.request_vim(VimKind::ProjectFeedback(idx));
            }
            ActionKind::MasterPlanAppend(idx) => {
                self.request_vim(VimKind::MasterPlanAppend(idx));
            }
            ActionKind::CycleTag => {
                if let Some(pidx) = pidx {
                    let proj = &mut self.projects[pidx];
                    proj.color_tag = proj.color_tag.cycle();
                    proj.save_color_tag();
                    let msg = format!("{}: {}", proj.name, proj.color_tag.label());
                    self.notify(msg);
                }
            }
            ActionKind::CycleScope => {
                if let Some(pidx) = pidx {
                    let proj = &mut self.projects[pidx];
                    proj.scope = proj.scope.cycle();
                    proj.save_scope();
                    let msg = format!("{}: [{}]", proj.name, proj.scope.label());
                    self.notify(msg);
                }
            }
            ActionKind::CycleTemp => {
                if let Some(pidx) = pidx {
                    let proj = &mut self.projects[pidx];
                    proj.temperature = match proj.temperature {
                        Temperature::Hot => Temperature::Cold,
                        Temperature::Cold => Temperature::Hot,
                        Temperature::Ignored => Temperature::Cold,
                    };
                    proj.save_temperature();
                    let msg = format!("{}: {}", proj.name, proj.temperature.label());
                    self.categorize_projects();
                    self.notify(msg);
                }
            }
            ActionKind::CycleLifecycle => {
                // OPT-013: cycle lifecycle stage for selected project
                if let Some(pidx) = pidx {
                    let proj = &mut self.projects[pidx];
                    proj.lifecycle_stage = proj.lifecycle_stage.cycle();
                    proj.save_lifecycle_stage();
                    let msg = format!("{}: lifecycle={}", proj.name, proj.lifecycle_stage.label());
                    self.notify(msg);
                }
            }
            ActionKind::IgnoreProject => {
                if let Some(pidx) = pidx {
                    let proj = &mut self.projects[pidx];
                    proj.temperature = if proj.temperature == Temperature::Ignored {
                        Temperature::Cold
                    } else {
                        Temperature::Ignored
                    };
                    proj.save_temperature();
                    let msg = format!("{}: {}", proj.name, proj.temperature.label());
                    self.categorize_projects();
                    self.notify(msg);
                }
            }
            ActionKind::DeprecateProject => {
                if let Some(pidx) = pidx {
                    self.sub = SubView::ConfirmDeprecate(pidx);
                }
            }
            ActionKind::CompleteProject => {
                if let Some(pidx) = pidx {
                    self.sub = SubView::ConfirmComplete(pidx);
                }
            }
            ActionKind::ReloadProjects => {
                self.reload_projects();
                self.notify("Reloaded".into());
            }
            ActionKind::GitCommit => {
                if let Some(pidx) = pidx {
                    let (name, path) = {
                        let proj = &self.projects[pidx];
                        (proj.name.clone(), proj.path.clone())
                    };
                    let status = orrch_core::git::check_status(&path);
                    if !status.has_repo {
                        self.notify(format!("{name}: no git repo"));
                    } else if status.dirty_count == 0 && status.unpushed == 0 {
                        self.notify(format!("{name}: nothing to commit"));
                    } else {
                        match orrch_core::git::spawn_commit_session(&path, &name) {
                            Ok(session) => {
                                self.notify(format!("{name}: committing via Claude ({session})"))
                            }
                            Err(e) => self.notify(format!("{name}: git failed — {e}")),
                        }
                    }
                }
            }
            ActionKind::GitCommitAll => {
                let spawned = orrch_core::git::spawn_commit_all(&self.projects_dir);
                if spawned.is_empty() {
                    self.notify("No projects need committing".into());
                } else {
                    let names: Vec<_> = spawned.iter().map(|(n, _)| n.as_str()).collect();
                    self.notify(format!(
                        "Committing {} projects: {}",
                        spawned.len(),
                        names.join(", ")
                    ));
                }
            }
            ActionKind::CycleDefaultEngine => {
                // ENG-006: cycle Config.default_engine through library engine ids
                // + "(none)", persisting via Config::save(). Reload-then-save so
                // we don't clobber other config fields.
                let ids: Vec<String> = self.library_models.iter().map(|m| m.name.clone()).collect();
                let mut cfg = orrch_core::Config::load();
                let next = match &cfg.default_engine {
                    None => ids.first().cloned(),
                    Some(cur) => match ids.iter().position(|n| n == cur) {
                        // advance; wrap past the last id back to None ("(none)")
                        Some(i) if i + 1 < ids.len() => Some(ids[i + 1].clone()),
                        Some(_) => None,
                        None => ids.first().cloned(),
                    },
                };
                cfg.default_engine = next.clone();
                match cfg.save() {
                    Ok(()) => self.notify(format!(
                        "Default engine → {}",
                        next.unwrap_or_else(|| "(none)".to_string())
                    )),
                    Err(e) => self.notify(format!("Failed to save default engine: {e}")),
                }
            }
            ActionKind::IntegrateInbox(idx) => {
                if let Some(proj) = self.projects.get(idx) {
                    let path = proj.path.clone();
                    let name = proj.name.clone();
                    let goal = format!(
                        "Call MCP tool `mcp__orrchestrator__incorporate_inbox` with project_dir=\"{}\" to incorporate pending inbox items into PLAN.md.",
                        path.display()
                    );
                    match orrch_core::git::spawn_goal_session(&path, &name, &goal) {
                        Ok(_) => self.notify("Inbox integration session spawned".into()),
                        Err(e) => self.notify(format!("{name}: inbox integration failed — {e}")),
                    }
                }
            }
            ActionKind::KillSession(sid) => {
                self.pm.kill_session(&sid);
            }
            ActionKind::SubmitFeedback(_) => {
                self.open_feedback_confirm();
            }
            ActionKind::ResumeFeedback(_) => {
                if let Some(item) = self.feedback_items.get(self.feedback_selected) {
                    let path = item.path.clone();
                    let kind = VimKind::GlobalFeedback;
                    let title = self.vim_title(&kind);
                    self.vim_request = Some(VimRequest {
                        file: path,
                        kind,
                        title,
                    });
                }
            }
            ActionKind::DeleteFeedback(idx) => {
                self.sub = SubView::ConfirmDeleteFeedback(idx);
            }
        }
        Ok(())
    }

    // ─── Feedback Confirmation ────────────────────────────────────

    /// Open the feedback confirmation overlay for the selected draft.
    fn open_feedback_confirm(&mut self) {
        if let Some(item) = self.feedback_items.get(self.feedback_selected) {
            if item.status != FeedbackStatus::Draft {
                return;
            }
            // Read the feedback text
            let text = std::fs::read_to_string(&item.path).unwrap_or_default();
            if text.trim().is_empty() {
                self.notify("Feedback is empty — write something first".into());
                return;
            }

            // Auto-detect target projects (same as current routing)
            let auto_routes =
                orrch_core::feedback::identify_target_projects_pub(&text, &self.projects_dir);

            // Build the editable route list: auto-detected are enabled, all others disabled
            let mut routes: Vec<(String, PathBuf, bool)> = Vec::new();
            for (name, path) in &auto_routes {
                routes.push((name.clone(), path.clone(), true));
            }
            // Add remaining projects as disabled options
            for proj in &self.projects {
                if !routes.iter().any(|(n, _, _)| *n == proj.name) {
                    routes.push((proj.name.clone(), proj.path.clone(), false));
                }
            }

            self.confirm_routes = routes;
            self.confirm_route_selected = 0;
            self.confirm_feedback_text = text;
            self.confirm_feedback_type = item.feedback_type;
            self.sub = SubView::FeedbackConfirm(self.feedback_selected);
        }
    }

    fn key_feedback_confirm(&mut self, key: KeyCode, item_idx: usize) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Up => {
                if self.confirm_route_selected > 0 {
                    self.confirm_route_selected -= 1;
                }
            }
            KeyCode::Down => {
                if self.confirm_route_selected + 1 < self.confirm_routes.len() {
                    self.confirm_route_selected += 1;
                }
            }
            KeyCode::Char('p') => {
                // Toggle plan mode in the confirmation overlay
                self.confirm_feedback_type =
                    if self.confirm_feedback_type == orrch_core::FeedbackType::Plan {
                        orrch_core::FeedbackType::Feedback
                    } else {
                        orrch_core::FeedbackType::Plan
                    };
            }
            KeyCode::Char(' ') | KeyCode::Tab => {
                // Toggle selected route on/off
                if let Some(route) = self.confirm_routes.get_mut(self.confirm_route_selected) {
                    route.2 = !route.2;
                }
            }
            KeyCode::Enter => {
                // Confirm: process via Claude
                let enabled_routes: Vec<(String, PathBuf)> = self
                    .confirm_routes
                    .iter()
                    .filter(|(_, _, enabled)| *enabled)
                    .map(|(name, path, _)| (name.clone(), path.clone()))
                    .collect();

                // Get the feedback file info
                if let Some(item) = self.feedback_items.get(item_idx) {
                    let feedback_path = item.path.clone();
                    let filename = item.filename.clone();
                    let projects_dir = self.projects_dir.clone();
                    let text = self.confirm_feedback_text.clone();

                    let route_names: Vec<String> =
                        enabled_routes.iter().map(|(n, _)| n.clone()).collect();
                    let fb_type = self.confirm_feedback_type;

                    // Spawn Claude to process the feedback via /interpret-user-instructions
                    match spawn_feedback_processor(
                        &text,
                        &route_names,
                        &projects_dir,
                        fb_type,
                        &feedback_path,
                    ) {
                        Ok(session_name) => {
                            orrch_core::feedback::mark_as_processing(
                                &filename,
                                &projects_dir,
                                &route_names,
                                fb_type,
                                Some(&session_name),
                            );
                            self.reload_feedback();
                            self.notify(format!(
                                "Sent to Claude ({session_name}) — check Processing section"
                            ));
                            self.sub = SubView::List;
                        }
                        Err(e) => {
                            self.notify(format!("Failed to spawn processor: {e}"));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ─── App Menu ────────────────────────────────────────────────

    fn key_app_menu(&mut self, key: KeyCode) -> Result<()> {
        const ITEMS: &[(&str, &str)] = &[
            ("q", "Quit orrchestrator"),
            ("r", "Reload all projects"),
            ("g", "Git commit all projects"),
            ("v", "Show version info"),
        ];

        match key {
            KeyCode::Esc | KeyCode::Left => {
                self.sub = SubView::List;
            }
            KeyCode::Up => {
                // OPT-004: Up at top → exit menu (never trap)
                if self.app_menu_selected == 0 {
                    self.sub = SubView::List;
                } else {
                    self.app_menu_selected -= 1;
                }
            }
            KeyCode::Down => {
                if self.app_menu_selected + 1 < ITEMS.len() {
                    self.app_menu_selected += 1;
                }
            }
            KeyCode::Enter => {
                self.sub = SubView::List;
                match self.app_menu_selected {
                    0 => self.should_quit = true,
                    1 => {
                        self.reload_projects();
                        self.notify("Reloaded".into());
                    }
                    2 => {
                        let spawned = orrch_core::git::spawn_commit_all(&self.projects_dir);
                        let count = spawned.len();
                        self.notify(format!("Committing {count} projects"));
                    }
                    3 => self.notify("orrchestrator v0.1.0".into()),
                    _ => {}
                }
            }
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('r') => {
                self.sub = SubView::List;
                self.reload_projects();
                self.notify("Reloaded".into());
            }
            KeyCode::Char('g') => {
                self.sub = SubView::List;
                let spawned = orrch_core::git::spawn_commit_all(&self.projects_dir);
                self.notify(format!("Committing {} projects", spawned.len()));
            }
            KeyCode::Char('v') => {
                self.sub = SubView::List;
                self.notify("orrchestrator v0.1.0".into());
            }
            _ => {}
        }
        Ok(())
    }

    // ─── Sessions Tab ────────────────────────────────────────────

    /// Largest meaningful scroll offset for an inline-expanded session's
    /// preview. Equal to `total_captured_lines - viewport_lines`. The
    /// renderer treats the cached pane content (200 scrollback lines)
    /// as the upper bound; with a fixed 16-line viewport the user can
    /// see ~184 lines of history before hitting the top.
    fn key_sessions_tab(&mut self, key: KeyCode) -> Result<()> {
        // Cockpit layout (Hypervise > Sessions): the inspector is always
        // on, selection drives it instantly, and the inline-expand /
        // prompt-row navigation has been retired. Keys are flat:
        //   ↑/↓     navigate roster
        //   PgUp/PgDn  jump 5 rows
        //   Home/End   first / last row
        //   Enter   open the full-screen ExpandedSession view
        //   i / p   activate the inspector prompt input
        //   T       jump to the first session in the triage strip
        //   o       focus the selected session's external tmux window
        //   m       minimize that window
        //   x / Del kill the selected session (asks for confirmation)
        //   L       toggle the session log browser
        //   R       force-refresh the session list
        //   q       quit
        if self.session_prompt_active {
            return self.key_sessions_prompt_input(key);
        }
        let len = self.managed_sessions.len();
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('R') => {
                self.managed_sessions = orrch_core::windows::list_all_sessions();
                self.notify("Sessions refreshed".into());
            }
            KeyCode::Up => {
                if self.session_tab_selected == 0 {
                    self.focus_depth = 0;
                } else {
                    self.session_tab_selected -= 1;
                }
            }
            KeyCode::Down => {
                if len > 0 && self.session_tab_selected + 1 < len {
                    self.session_tab_selected += 1;
                }
            }
            KeyCode::PageUp => {
                self.session_tab_selected = self.session_tab_selected.saturating_sub(5);
            }
            KeyCode::PageDown => {
                if len > 0 {
                    self.session_tab_selected = (self.session_tab_selected + 5).min(len - 1);
                }
            }
            KeyCode::Home => {
                self.session_tab_selected = 0;
            }
            KeyCode::End => {
                if len > 0 {
                    self.session_tab_selected = len - 1;
                }
            }
            KeyCode::Enter => {
                if let Some(s) = self.managed_sessions.get(self.session_tab_selected) {
                    let name = s.name.clone();
                    self.expanded_pane_content.clear();
                    self.expanded_pane_last_capture = None;
                    self.expanded_pending_esc = None;
                    self.session_prompt_active = false;
                    self.session_prompt_buffer.clear();
                    self.session_prompt_caret = 0;
                    self.sub = SubView::ExpandedSession(name);
                }
            }
            KeyCode::Char('i') | KeyCode::Char('p') => {
                // Activate the inspector prompt input. Keystrokes thereafter
                // accumulate into session_prompt_buffer until Enter (send)
                // or Esc (cancel).
                if self
                    .managed_sessions
                    .get(self.session_tab_selected)
                    .is_some()
                {
                    self.session_prompt_active = true;
                    self.session_prompt_buffer.clear();
                    self.session_prompt_caret = 0;
                }
            }
            KeyCode::Char('T') => {
                // Jump to the first WaitingForInput / Dead session.
                use orrch_core::windows::SessionStatus;
                if let Some((idx, _)) = self.managed_sessions.iter().enumerate().find(|(_, s)| {
                    matches!(
                        s.status,
                        SessionStatus::WaitingForInput | SessionStatus::Dead
                    )
                }) {
                    self.session_tab_selected = idx;
                }
            }
            KeyCode::Char('o') => {
                if let Some(s) = self.managed_sessions.get(self.session_tab_selected) {
                    orrch_core::windows::select_and_focus(s.category, s.index);
                }
            }
            KeyCode::Char('m') => {
                if let Some(s) = self.managed_sessions.get(self.session_tab_selected) {
                    let title = format!("[orrch] {}", s.category.label());
                    orrch_core::windows::minimize_window(&title);
                    self.notify(format!("Minimized {}", s.category.label()));
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(s) = self.managed_sessions.get(self.session_tab_selected) {
                    let name = s.name.clone();
                    self.sub = SubView::ConfirmKillSession(name);
                }
            }
            KeyCode::Char('L') => {
                let log_dir = self
                    .projects_dir
                    .join("orrchestrator")
                    .join(".session-logs");
                self.session_logs = orrch_core::windows::load_session_logs(&log_dir, 50);
                self.session_logs_selected = 0;
                self.session_log_view = !self.session_log_view;
                self.session_log_scroll = 0;
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle a keystroke while the inline-prompt textarea is active. Keys
    /// accumulate into `session_prompt_buffer`; Enter sends the buffer to
    /// the target session (via `tmux send-keys`, which appends Enter so the
    /// session treats it as a submitted message); Esc cancels.
    fn key_sessions_prompt_input(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char(c) => {
                let byte_pos = self
                    .session_prompt_buffer
                    .char_indices()
                    .nth(self.session_prompt_caret)
                    .map(|(b, _)| b)
                    .unwrap_or(self.session_prompt_buffer.len());
                self.session_prompt_buffer.insert(byte_pos, c);
                self.session_prompt_caret += 1;
            }
            KeyCode::Backspace => {
                if self.session_prompt_caret > 0 {
                    self.session_prompt_caret -= 1;
                    let start = self
                        .session_prompt_buffer
                        .char_indices()
                        .nth(self.session_prompt_caret)
                        .map(|(b, _)| b)
                        .unwrap_or(0);
                    let end = self
                        .session_prompt_buffer
                        .char_indices()
                        .nth(self.session_prompt_caret + 1)
                        .map(|(b, _)| b)
                        .unwrap_or(self.session_prompt_buffer.len());
                    self.session_prompt_buffer.replace_range(start..end, "");
                }
            }
            KeyCode::Left => {
                if self.session_prompt_caret > 0 {
                    self.session_prompt_caret -= 1;
                }
            }
            KeyCode::Right => {
                let len = self.session_prompt_buffer.chars().count();
                if self.session_prompt_caret < len {
                    self.session_prompt_caret += 1;
                }
            }
            KeyCode::Home => self.session_prompt_caret = 0,
            KeyCode::End => self.session_prompt_caret = self.session_prompt_buffer.chars().count(),
            KeyCode::Enter => {
                let buf = std::mem::take(&mut self.session_prompt_buffer);
                self.session_prompt_caret = 0;
                self.session_prompt_active = false;
                if let Some(s) = self.managed_sessions.get(self.session_tab_selected) {
                    let cat = s.category;
                    let idx = s.index;
                    let name = s.name.clone();
                    if !buf.is_empty() {
                        let sent = orrch_core::windows::send_keys_to_session(cat, idx, &buf);
                        if sent {
                            self.notify(format!("→ {name}: sent {} chars", buf.len()));
                        } else {
                            self.notify(format!("→ {name}: tmux send-keys failed"));
                        }
                    }
                }
            }
            KeyCode::Esc => {
                self.session_prompt_active = false;
                self.session_prompt_buffer.clear();
                self.session_prompt_caret = 0;
            }
            _ => {}
        }
        Ok(())
    }

    /// Handle a key event while a Hypervise session is expanded inline.
    ///
    /// Routes every keystroke to `tmux send-keys` for the target session,
    /// with one exception: `Esc` is buffered. A second `Esc` within 500ms
    /// exits expanded mode; a single `Esc` after the window expires is
    /// forwarded to the session (so vim/htop-style apps inside the pane
    /// still see Esc when the user means to send it).
    fn handle_expanded_session_key(
        &mut self,
        code: KeyCode,
        _modifiers: KeyModifiers,
        name: String,
    ) -> Result<()> {
        use std::time::{Duration, Instant};
        const LEFT_DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(500);

        // Resolve target session by NAME (not index — the index can shift
        // when sessions are added or removed). If it's gone, drop back to
        // the list cleanly.
        let Some(s) = self.managed_sessions.iter().find(|s| s.name == name) else {
            self.expanded_pending_esc = None;
            self.sub = SubView::List;
            return Ok(());
        };
        let cat = s.category;
        let win = s.index;

        // Double-Left within 500ms exits the focused view back to the
        // Hypervise list. Single Left moves the prompt-buffer caret.
        if code == KeyCode::Left {
            let now = Instant::now();
            if let Some(prev) = self.expanded_pending_esc
                && now.duration_since(prev) <= LEFT_DOUBLE_TAP_WINDOW
            {
                self.expanded_pending_esc = None;
                self.session_prompt_buffer.clear();
                self.session_prompt_caret = 0;
                self.sub = SubView::List;
                return Ok(());
            }
            self.expanded_pending_esc = Some(now);
            // Also do the caret move — the second-Left exit takes
            // precedence above; if the user only single-taps, the caret
            // moves and we reset the timer on the next non-Left.
            if self.session_prompt_caret > 0 {
                self.session_prompt_caret -= 1;
            }
            return Ok(());
        }

        // Any non-Left key cancels a pending double-Left.
        self.expanded_pending_esc = None;

        match code {
            KeyCode::Char(c) => {
                let byte_pos = self
                    .session_prompt_buffer
                    .char_indices()
                    .nth(self.session_prompt_caret)
                    .map(|(b, _)| b)
                    .unwrap_or(self.session_prompt_buffer.len());
                self.session_prompt_buffer.insert(byte_pos, c);
                self.session_prompt_caret += 1;
            }
            KeyCode::Backspace => {
                if self.session_prompt_caret > 0 {
                    self.session_prompt_caret -= 1;
                    let start = self
                        .session_prompt_buffer
                        .char_indices()
                        .nth(self.session_prompt_caret)
                        .map(|(b, _)| b)
                        .unwrap_or(0);
                    let end = self
                        .session_prompt_buffer
                        .char_indices()
                        .nth(self.session_prompt_caret + 1)
                        .map(|(b, _)| b)
                        .unwrap_or(self.session_prompt_buffer.len());
                    self.session_prompt_buffer.replace_range(start..end, "");
                }
            }
            KeyCode::Right => {
                let len = self.session_prompt_buffer.chars().count();
                if self.session_prompt_caret < len {
                    self.session_prompt_caret += 1;
                }
            }
            KeyCode::Home => self.session_prompt_caret = 0,
            KeyCode::End => self.session_prompt_caret = self.session_prompt_buffer.chars().count(),
            KeyCode::Enter => {
                let buf = std::mem::take(&mut self.session_prompt_buffer);
                self.session_prompt_caret = 0;
                if !buf.is_empty() {
                    let sent = orrch_core::windows::send_keys_to_session(cat, win, &buf);
                    if sent {
                        self.notify(format!("→ {name}: sent {} chars", buf.len()));
                    } else {
                        self.notify(format!("→ {name}: tmux send-keys failed"));
                    }
                }
            }
            KeyCode::Esc => {
                // Esc clears the prompt buffer (does NOT exit — that's Left Left).
                self.session_prompt_buffer.clear();
                self.session_prompt_caret = 0;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn key_session_log_browser(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.session_log_view = false;
                self.session_log_scroll = 0;
            }
            KeyCode::Up => {
                if self.session_log_scroll > 0 {
                    self.session_log_scroll -= 1;
                } else if self.session_logs_selected > 0 {
                    self.session_logs_selected -= 1;
                    self.session_log_scroll = 0;
                }
            }
            KeyCode::Down => {
                if self.session_logs_selected + 1 < self.session_logs.len() {
                    self.session_logs_selected += 1;
                    self.session_log_scroll = 0;
                }
            }
            KeyCode::PageUp => {
                self.session_log_scroll = self.session_log_scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.session_log_scroll += 10;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_steer_session(&mut self, key: KeyCode, session_idx: usize) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Enter => {
                let text = self.steer_buf.trim().to_string();
                if !text.is_empty()
                    && let Some(s) = self.managed_sessions.get(session_idx)
                {
                    let cat = s.category;
                    let idx = s.index;
                    orrch_core::windows::send_keys_to_session(cat, idx, &text);
                    self.notify(format!("Sent to {}: {}", s.name, text));
                }
                self.steer_buf.clear();
                self.sub = SubView::List;
            }
            KeyCode::Backspace => {
                self.steer_buf.pop();
            }
            KeyCode::Char(c) => {
                self.steer_buf.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    // ─── OPT-005: Set Logo Path ──────────────────────────────────

    fn key_set_logo_path(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::ProjectDetail(proj_idx);
            }
            KeyCode::Enter => {
                let input = self.logo_path_input.trim().to_string();
                if let Some(proj) = self.projects.get_mut(proj_idx) {
                    proj.logo_path = if input.is_empty() {
                        None
                    } else {
                        Some(input.clone())
                    };
                    proj.save_logo_path();
                    let msg = if input.is_empty() {
                        format!("{}: logo cleared", proj.name)
                    } else {
                        format!("{}: logo set", proj.name)
                    };
                    self.notify(msg);
                }
                self.logo_path_input.clear();
                self.sub = SubView::ProjectDetail(proj_idx);
            }
            KeyCode::Backspace => {
                self.logo_path_input.pop();
            }
            KeyCode::Char(c) => {
                self.logo_path_input.push(c);
            }
            _ => {}
        }
        Ok(())
    }

    // ─── Confirm Kill Session (90d) ──────────────────────────────

    fn key_confirm_kill_session(&mut self, key: KeyCode) -> Result<()> {
        let name = if let SubView::ConfirmKillSession(ref n) = self.sub {
            n.clone()
        } else {
            self.sub = SubView::List;
            return Ok(());
        };
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                // Find the session category by name and kill it
                let maybe = self
                    .managed_sessions
                    .iter()
                    .find(|s| s.name == name)
                    .map(|s| s.category);
                if let Some(cat) = maybe {
                    orrch_core::windows::kill_session(cat, &name);
                    self.managed_sessions = orrch_core::windows::list_all_sessions();
                    self.session_tab_selected = self
                        .session_tab_selected
                        .min(self.managed_sessions.len().saturating_sub(1));
                    self.notify(format!("Killed {name}"));
                }
                self.sub = SubView::List;
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }

    // ─── Commit Review ──────────────────────────────────────────

    /// Open the commit review overlay — scan instructions_inbox.md files for pending entries.
    pub fn open_commit_review(&mut self, feedback_idx: usize) {
        let item = match self.feedback_items.get(feedback_idx) {
            Some(i) => i,
            None => return,
        };
        if item.status != FeedbackStatus::Processed {
            return;
        }

        // Scan all project instructions_inbox.md files for entries with "Executed: pending"
        let mut packages = Vec::new();
        for proj in &self.projects {
            let inbox_path = proj.path.join("instructions_inbox.md");
            if let Ok(content) = std::fs::read_to_string(&inbox_path) {
                // Find all pending entries (split on "---" and look for "Executed: pending")
                for entry in content.split("\n---\n") {
                    if entry.contains("Executed: pending") {
                        let preview: String = entry
                            .lines()
                            .filter(|l| !l.trim().is_empty())
                            .take(5)
                            .collect::<Vec<_>>()
                            .join("\n");
                        packages.push(CommitPackage {
                            project_name: proj.name.clone(),
                            project_dir: proj.path.clone(),
                            entry_preview: preview,
                            entry_full: entry.to_string(),
                        });
                    }
                }
            }
        }

        // Also check workspace-level instructions_inbox.md
        let ws_ib = self.projects_dir.join("instructions_inbox.md");
        if let Ok(content) = std::fs::read_to_string(&ws_ib) {
            for entry in content.split("\n---\n") {
                if entry.contains("Executed: pending") {
                    let preview: String = entry
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .take(5)
                        .collect::<Vec<_>>()
                        .join("\n");
                    packages.push(CommitPackage {
                        project_name: "(workspace)".into(),
                        project_dir: self.projects_dir.clone(),
                        entry_preview: preview,
                        entry_full: entry.to_string(),
                    });
                }
            }
        }

        self.commit_packages = packages;
        self.commit_scroll = 0;
        self.commit_correction_text.clear();
        self.commit_typing_correction = false;
        self.commit_correction_session = None;
        self.sub = SubView::CommitReview(feedback_idx);
    }

    fn key_commit_review(&mut self, key: KeyCode, feedback_idx: usize) -> Result<()> {
        if self.commit_typing_correction {
            // In correction text input mode
            match key {
                KeyCode::Esc => {
                    self.commit_typing_correction = false;
                    self.commit_correction_text.clear();
                }
                KeyCode::Enter => {
                    if !self.commit_correction_text.trim().is_empty() {
                        // Send correction to Claude
                        let correction = self.commit_correction_text.clone();
                        let projects_dir = self.projects_dir.clone();
                        match spawn_correction_processor(
                            &correction,
                            &self.commit_packages,
                            &projects_dir,
                        ) {
                            Ok(session_name) => {
                                self.commit_correction_session = Some(session_name.clone());
                                self.commit_typing_correction = false;
                                self.commit_correction_text.clear();
                                self.sub = SubView::CommitCorrecting(feedback_idx);
                                self.notify(format!("Correcting via Claude ({session_name})"));
                            }
                            Err(e) => self.notify(format!("Correction failed: {e}")),
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.commit_correction_text.pop();
                }
                KeyCode::Char(c) => {
                    self.commit_correction_text.push(c);
                }
                _ => {}
            }
            return Ok(());
        }

        match key {
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Up => {
                self.commit_scroll = self.commit_scroll.saturating_sub(1);
            }
            KeyCode::Down => {
                self.commit_scroll += 1;
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                // Approve — commit to routed
                if let Some(item) = self.feedback_items.get(feedback_idx) {
                    let filename = item.filename.clone();
                    orrch_core::mark_as_routed(&filename, &self.projects_dir);
                    self.reload_feedback();
                    self.reload_projects();
                    let count = self.commit_packages.len();
                    self.notify(format!(
                        "Committed {count} instruction package(s) to projects"
                    ));
                }
                self.sub = SubView::List;
            }
            KeyCode::Char('n') | KeyCode::Char('e') => {
                // Reject — enter correction mode
                self.commit_typing_correction = true;
                self.commit_correction_text.clear();
            }
            KeyCode::Char('d') => {
                // Deny — remove all pending entries from project instructions_inbox.md files, return to draft
                let removed = self.deny_commit(feedback_idx);
                self.notify(format!(
                    "Denied — removed {removed} entries, returned to draft"
                ));
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_commit_correcting(&mut self, key: KeyCode, feedback_idx: usize) -> Result<()> {
        // Check if the correction session has finished
        if let Some(ref session) = self.commit_correction_session {
            let exists = std::process::Command::new("tmux")
                .args(["has-session", "-t", session])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !exists {
                // Claude finished — refresh packages and return to review
                self.commit_correction_session = None;
                self.open_commit_review(feedback_idx);
                self.notify("Correction complete — review revised packages".into());
                return Ok(());
            }
        }

        if key == KeyCode::Esc {
            // Cancel waiting — go back to review
            if let Some(ref session) = self.commit_correction_session {
                let _ = std::process::Command::new("tmux")
                    .args(["kill-session", "-t", session])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            self.commit_correction_session = None;
            self.sub = SubView::CommitReview(feedback_idx);
        }
        Ok(())
    }

    /// Deny a commit — remove ONLY the specific entries from this processing run
    /// (identified by matching against commit_packages), and return feedback to draft.
    fn deny_commit(&mut self, feedback_idx: usize) -> usize {
        let mut removed = 0;

        // Build a set of entry texts that belong to THIS processing run
        // (the ones displayed in the commit review overlay)
        let package_texts: Vec<String> = self
            .commit_packages
            .iter()
            .map(|pkg| pkg.entry_full.trim().to_string())
            .collect();

        // For each project that had packages, scan its instructions_inbox.md and remove only matching entries
        let mut seen_dirs = std::collections::HashSet::new();
        for pkg in &self.commit_packages {
            if !seen_dirs.insert(pkg.project_dir.clone()) {
                continue; // already processed this project
            }
            let inbox_path = pkg.project_dir.join("instructions_inbox.md");
            let Ok(content) = std::fs::read_to_string(&inbox_path) else {
                continue;
            };

            let mut kept = Vec::new();
            let mut current_entry = String::new();
            for line in content.lines() {
                if line == "---" && !current_entry.is_empty() {
                    let trimmed = current_entry.trim().to_string();
                    if package_texts
                        .iter()
                        .any(|pt| trimmed.contains(pt.as_str()) || pt.contains(trimmed.as_str()))
                    {
                        removed += 1;
                    } else {
                        kept.push(current_entry.clone());
                    }
                    current_entry.clear();
                    continue;
                }
                current_entry.push_str(line);
                current_entry.push('\n');
            }
            // Handle last entry (no trailing ---)
            if !current_entry.trim().is_empty() {
                let trimmed = current_entry.trim().to_string();
                if package_texts
                    .iter()
                    .any(|pt| trimmed.contains(pt.as_str()) || pt.contains(trimmed.as_str()))
                {
                    removed += 1;
                } else {
                    kept.push(current_entry);
                }
            }

            let new_content = kept.join("\n---\n");
            if new_content.trim().is_empty() {
                let _ = std::fs::remove_file(&inbox_path);
            } else {
                let _ = std::fs::write(&inbox_path, new_content);
            }
        }

        // Return feedback file to draft
        if let Some(item) = self.feedback_items.get(feedback_idx) {
            let feedback_dir = self.projects_dir.join(".feedback");
            let mut status_map = orrch_core::feedback::load_status_map_pub(&feedback_dir);
            if let Some(meta) = status_map.get_mut(&item.filename) {
                meta.status = FeedbackStatus::Draft;
                meta.routes.clear();
                meta.submitted_at = None;
                meta.tmux_session = None;
            }
            orrch_core::feedback::save_status_map_pub(&feedback_dir, &status_map);
        }
        self.reload_feedback();

        removed
    }

    // ─── New Project Wizard ──────────────────────────────────────

    fn key_new_project_name(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            KeyCode::Enter => {
                let name = self.new_project_name.trim().to_string();
                if name.is_empty() {
                    self.new_project_error = Some("Name cannot be empty".into());
                    return Ok(());
                }
                // Validate: no spaces, no special chars except hyphens/underscores
                if name.contains(|c: char| {
                    c.is_whitespace() || "/$@!#%^&*()+=[]{}|;:',<>?\"".contains(c)
                }) {
                    self.new_project_error =
                        Some("Use lowercase letters, numbers, hyphens only".into());
                    return Ok(());
                }
                let target = self.projects_dir.join(&name);
                if target.exists() {
                    self.new_project_error = Some(format!("'{}' already exists", name));
                    return Ok(());
                }
                self.new_project_error = None;
                self.sub = SubView::NewProjectScope;
            }
            KeyCode::Backspace => {
                self.new_project_name.pop();
                self.new_project_error = None;
            }
            KeyCode::Char(c) => {
                self.new_project_name.push(c);
                self.new_project_error = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_new_project_scope(&mut self, key: KeyCode) -> Result<()> {
        use orrch_core::Scope;
        match key {
            KeyCode::Esc => {
                self.sub = SubView::NewProjectName;
            }
            KeyCode::Tab | KeyCode::Down => {
                self.new_project_scope = match self.new_project_scope {
                    Scope::Personal => Scope::Private,
                    Scope::Private => Scope::Public,
                    Scope::Public => Scope::Commercial,
                    Scope::Commercial => Scope::Personal,
                };
            }
            KeyCode::Up => {
                self.new_project_scope = match self.new_project_scope {
                    Scope::Personal => Scope::Commercial,
                    Scope::Private => Scope::Personal,
                    Scope::Public => Scope::Private,
                    Scope::Commercial => Scope::Public,
                };
            }
            KeyCode::Enter => {
                self.sub = SubView::NewProjectConfirm;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_new_project_confirm(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Esc => {
                self.sub = SubView::NewProjectScope;
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                let name = self.new_project_name.trim().to_string();
                let path = self.projects_dir.join(&name);
                match self.create_new_project(&path) {
                    Ok(()) => {
                        self.reload_projects();
                        // Select the new project and spawn a "create plan" session
                        if let Some(idx) = self.projects.iter().position(|p| p.name == name) {
                            self.spawn_project_idx = idx;
                            let p = self.projects[idx].path.clone();
                            let _ = self.spawn_session(&p, BackendKind::Claude, Some("Create a master development plan for this project. Read any existing files for context, then write a comprehensive PLAN.md with architecture decisions, feature roadmap, and technical stack."));
                            self.notify(format!("Created {} — spawning plan session", name));
                        } else {
                            self.notify(format!("Created {}", name));
                        }
                    }
                    Err(e) => {
                        self.new_project_error = Some(format!("Failed: {e}"));
                        self.sub = SubView::NewProjectName;
                        return Ok(());
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Char('n') => {
                self.sub = SubView::NewProjectName;
            }
            _ => {}
        }
        Ok(())
    }

    /// Create the project directory and scaffold files.
    ///
    /// Delegates to `orrch_core::create_project_scaffold` so the TUI
    /// "New Project" flow writes the same starter set (`.scope`, optional
    /// `.orrtemp`, `CLAUDE.md`, `PLAN.md`) as the intake pipeline's
    /// "NEW PROJECT:" branch. The `path` argument must be directly under the
    /// projects directory — its final component becomes the project name.
    fn create_new_project(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let projects_dir = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("project path has no parent directory"))?;
        let name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("project path has no name component"))?
            .to_string_lossy()
            .into_owned();

        let scaffold = orrch_core::ProjectScaffold {
            name: &name,
            scope: self.new_project_scope,
            temperature: self.new_project_temp,
            summary: "",
        };
        orrch_core::create_project_scaffold(projects_dir, &scaffold)?;
        Ok(())
    }

    // ─── Nvim Integration ─────────────────────────────────────────

    /// Build a descriptive window title for an nvim editing session.
    fn vim_title(&self, kind: &VimKind) -> String {
        match kind {
            VimKind::GlobalFeedback => "[orrchestrator] Feedback".into(),
            VimKind::ProjectFeedback(idx) => {
                let name = self
                    .projects
                    .get(*idx)
                    .map(|p| p.name.as_str())
                    .unwrap_or("?");
                format!("[orrchestrator] {name} Feedback")
            }
            VimKind::MasterPlanAppend(idx) => {
                let name = self
                    .projects
                    .get(*idx)
                    .map(|p| p.name.as_str())
                    .unwrap_or("?");
                format!("[orrchestrator] {name} Master Plan")
            }
            VimKind::NewIdea => "[orrchestrator] New Idea".into(),
            VimKind::IntakeReview => "[orrchestrator] Intake Review".into(),
            VimKind::PlanFile => "[orrchestrator] Plan".into(),
        }
    }

    /// Request an external nvim session. Creates the temp file and sets vim_request.
    fn request_vim(&mut self, kind: VimKind) {
        let file = match &kind {
            VimKind::GlobalFeedback => {
                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                orrch_core::vault::save_idea(&vault, "").ok()
            }
            VimKind::ProjectFeedback(_) => orrch_core::create_draft(&self.projects_dir).ok(),
            VimKind::MasterPlanAppend(_) => {
                orrch_core::create_append_draft(&self.projects_dir).ok()
            }
            VimKind::NewIdea => {
                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                orrch_core::vault::save_idea(&vault, "").ok()
            }
            VimKind::IntakeReview | VimKind::PlanFile => {
                // These use existing files — handled by caller
                None
            }
        };
        if let Some(file) = file {
            let title = self.vim_title(&kind);
            self.vim_request = Some(VimRequest { file, kind, title });
        }
    }

    /// Called by the main loop when a pending editor's nvim process exits.
    /// Also called after blocking nvim in the same terminal.
    pub fn handle_vim_complete(&mut self, file: &std::path::Path, kind: VimKind) {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        if text.trim().is_empty() {
            // Empty file — clean up
            let _ = std::fs::remove_file(file);
            return;
        }

        match kind {
            VimKind::GlobalFeedback => {
                // Saved to vault — appears in Intentions list
                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                self.ideas = orrch_core::vault::load_ideas(&vault);
                self.notify("Saved to Intentions".into());
                self.panel = Panel::Design;
                self.design_sub = DesignSub::Intentions;
                self.sub = SubView::List;
            }
            VimKind::ProjectFeedback(proj_idx) => {
                // Direct-route to specific project
                if let Some(proj) = self.projects.get(proj_idx) {
                    let name = proj.name.clone();
                    let path = proj.path.clone();
                    let ts = orrch_core::feedback::chrono_lite_timestamp();
                    let _ = orrch_core::feedback::append_to_inbox_direct(&text, &path, &ts);
                    self.reload_projects();
                    self.notify(format!("Feedback → {name}"));
                }
                // Clean up the temp file since it was directly routed
                let _ = std::fs::remove_file(file);
            }
            VimKind::MasterPlanAppend(proj_idx) => {
                if let Some(proj) = self.projects.get(proj_idx) {
                    let name = proj.name.clone();
                    let path = proj.path.clone();
                    let mp_path = path.join("MASTER_PLAN.md");
                    let ts = orrch_core::feedback::chrono_lite_timestamp();
                    let header = if !mp_path.exists() {
                        format!("# {name} — Master Plan\n")
                    } else {
                        String::new()
                    };
                    let appendix = format!("{header}\n---\n\n## Append: {ts}\n\n{}\n", text.trim());
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&mp_path)
                    {
                        let _ = f.write_all(appendix.as_bytes());
                    }
                    let _ = orrch_core::feedback::append_to_inbox_direct(
                        &format!("[Master Plan]\n{}", text.trim()),
                        &path,
                        &ts,
                    );
                    self.reload_projects();
                    self.notify(format!("Appended to {name} master plan"));
                }
                let _ = std::fs::remove_file(file);
            }
            VimKind::NewIdea => {
                // Already saved in vault dir by request_vim
                let vault = orrch_core::vault::vault_dir(&self.projects_dir);
                self.ideas = orrch_core::vault::load_ideas(&vault);
                self.notify("Saved".into());
            }
            VimKind::IntakeReview => {
                // Read edited optimized text back into the review
                if let Some(ref mut review) = self.intake_review {
                    review.optimized = text.clone();
                }
                self.notify("Optimized text updated — y=confirm N=reject".into());
                // Clean up the temp edit file
                let _ = std::fs::remove_file(file);
            }
            VimKind::PlanFile => {
                // User edited PLAN.md directly — reload all projects to pick up changes
                self.reload_projects();
                self.plans_refresh_project_list();
                self.notify("Plan updated".into());
            }
        }
        // Always reload library + workforce data after any nvim edit
        self.reload_all_library_data();
    }

    /// Check if any pending nvim editors have finished (called each tick by main loop).
    pub fn check_pending_editors(&mut self) {
        let mut completed = Vec::new();
        for (i, pe) in self.pending_editors.iter_mut().enumerate() {
            if let Ok(Some(_)) = pe.child.try_wait() {
                completed.push(i);
            }
        }
        for i in completed.into_iter().rev() {
            let pe = self.pending_editors.remove(i);
            self.handle_vim_complete(&pe.file, pe.kind);
        }
    }

    /// Reload feedback items from disk.
    pub fn reload_feedback(&mut self) {
        // Check for processing items that have completed (tmux session gone)
        for item in &self.feedback_items {
            if item.status == FeedbackStatus::Processing
                && orrch_core::check_processing_complete(&item.filename, &self.projects_dir)
            {
                orrch_core::mark_as_processed(&item.filename, &self.projects_dir);
            }
        }
        self.feedback_items = orrch_core::load_feedback_items(&self.projects_dir);
        // Sort by status group so display order matches navigation order:
        // Drafts first, then Processing/Processed, then Routed
        self.feedback_items.sort_by_key(|item| match item.status {
            FeedbackStatus::Draft => 0,
            FeedbackStatus::Processing => 1,
            FeedbackStatus::Processed => 1,
            FeedbackStatus::Routed => 2,
        });
    }

    // ─── Feedback Tab ────────────────────────────────────────────

    #[allow(dead_code)]
    fn key_feedback_tab(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('f') => {
                self.request_vim(VimKind::GlobalFeedback);
            }
            KeyCode::Char('R') => {
                self.reload_feedback();
                self.notify("Feedback reloaded".into());
            }
            KeyCode::Char('s') => {
                // Open confirmation overlay for selected draft
                self.open_feedback_confirm();
            }
            KeyCode::Char('r') => {
                // Resume editing — open in nvim
                if let Some(item) = self.feedback_items.get(self.feedback_selected)
                    && item.status == FeedbackStatus::Draft
                {
                    let path = item.path.clone();
                    let kind = VimKind::GlobalFeedback;
                    let title = self.vim_title(&kind);
                    self.vim_request = Some(VimRequest {
                        file: path,
                        kind,
                        title,
                    });
                }
            }
            KeyCode::Char('p') => {
                // Toggle plan mode on selected draft
                if let Some(item) = self.feedback_items.get(self.feedback_selected)
                    && item.status == FeedbackStatus::Draft
                {
                    let filename = item.filename.clone();
                    let new_type = if item.feedback_type == orrch_core::FeedbackType::Plan {
                        orrch_core::FeedbackType::Feedback
                    } else {
                        orrch_core::FeedbackType::Plan
                    };
                    orrch_core::set_feedback_type(&filename, &self.projects_dir, new_type);
                    self.reload_feedback();
                    self.notify(format!("→ {}", new_type.label()));
                }
            }
            KeyCode::Char('c') => {
                // Open commit review overlay for processed feedback
                if let Some(item) = self.feedback_items.get(self.feedback_selected)
                    && item.status == FeedbackStatus::Processed
                {
                    self.open_commit_review(self.feedback_selected);
                }
            }
            KeyCode::Char('u') => {
                // Recall — kill tmux if running, remove pending entries, return to draft
                if let Some(item) = self.feedback_items.get(self.feedback_selected)
                    && item.status != FeedbackStatus::Draft
                {
                    // Kill tmux session if still alive
                    if let Some(ref session) = item.tmux_session {
                        let _ = std::process::Command::new("tmux")
                            .args(["kill-session", "-t", session.as_str()])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                    let filename = item.filename.clone();
                    let routes = item.routes.clone();

                    // Scan routed projects and remove entries with "Executed: pending"
                    let mut removed = 0;
                    for route_name in &routes {
                        if let Some(proj) = self.projects.iter().find(|p| p.name == *route_name) {
                            let inbox_path = proj.path.join("instructions_inbox.md");
                            if let Ok(content) = std::fs::read_to_string(&inbox_path) {
                                let mut kept = Vec::new();
                                for entry in content.split("\n---\n") {
                                    if entry.contains("Executed: pending") {
                                        removed += 1;
                                    } else {
                                        kept.push(entry.to_string());
                                    }
                                }
                                let new_content = kept.join("\n---\n");
                                if new_content.trim().is_empty() {
                                    let _ = std::fs::remove_file(&inbox_path);
                                } else {
                                    let _ = std::fs::write(&inbox_path, new_content);
                                }
                            }
                        }
                    }

                    // Return to draft
                    let feedback_dir = self.projects_dir.join(".feedback");
                    let mut status_map = orrch_core::feedback::load_status_map_pub(&feedback_dir);
                    if let Some(meta) = status_map.get_mut(&filename) {
                        meta.status = FeedbackStatus::Draft;
                        meta.routes.clear();
                        meta.submitted_at = None;
                        meta.tmux_session = None;
                    }
                    orrch_core::feedback::save_status_map_pub(&feedback_dir, &status_map);
                    self.reload_feedback();
                    self.reload_projects();
                    self.notify(format!(
                        "Recalled — {removed} pending entries removed, returned to draft"
                    ));
                }
            }
            KeyCode::Char('d') => {
                // Confirm delete
                if !self.feedback_items.is_empty() {
                    self.sub = SubView::ConfirmDeleteFeedback(self.feedback_selected);
                }
            }
            KeyCode::Enter => {
                if let Some(item) = self.feedback_items.get(self.feedback_selected) {
                    match item.status {
                        FeedbackStatus::Draft => self.open_feedback_confirm(),
                        FeedbackStatus::Processed => {
                            self.open_commit_review(self.feedback_selected)
                        }
                        _ => {}
                    }
                }
            }
            KeyCode::Up => {
                if self.feedback_selected == 0 {
                    self.focus_depth = 0;
                } else {
                    self.feedback_selected -= 1;
                }
            }
            KeyCode::Down
                if !self.feedback_items.is_empty()
                    && self.feedback_selected < self.feedback_items.len() - 1 =>
            {
                self.feedback_selected += 1;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_confirm_delete_feedback(&mut self, key: KeyCode, idx: usize) -> Result<()> {
        if (key == KeyCode::Char('y') || key == KeyCode::Char('Y'))
            && let Some(item) = self.feedback_items.get(idx)
        {
            let filename = item.filename.clone();
            orrch_core::delete_feedback(&filename, &self.projects_dir);
            self.reload_feedback();
            if self.feedback_selected > 0 && self.feedback_selected >= self.feedback_items.len() {
                self.feedback_selected = self.feedback_items.len().saturating_sub(1);
            }
            self.notify("Deleted".into());
        }
        self.sub = SubView::List;
        Ok(())
    }

    fn key_routing_summary(&mut self, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Enter => {
                for (_, path) in &self.routing_result.clone() {
                    let _ =
                        self.spawn_session(path, BackendKind::Claude, Some(CONTINUE_DEV_PROMPT));
                }
                self.routing_result.clear();
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.routing_result.clear();
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }

    fn key_confirm_deprecate(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        if key == KeyCode::Char('y') || key == KeyCode::Char('Y') {
            let proj_data = self
                .projects
                .get(proj_idx)
                .map(|p| (p.name.clone(), p.path.clone()));
            if let Some((name, src)) = proj_data {
                let dest = self.projects_dir.join("deprecated").join(&name);
                let _ = std::fs::create_dir_all(self.projects_dir.join("deprecated"));
                if dest.exists() {
                    self.notify(format!("deprecated/{name} already exists"));
                } else if let Err(e) = std::fs::rename(&src, &dest) {
                    self.notify(format!("Move failed: {e}"));
                } else {
                    self.reload_projects();
                    self.project_selected = self
                        .project_selected
                        .min(self.projects.len().saturating_sub(1));
                    self.notify(format!("{name} → deprecated/"));
                }
            }
        }
        self.sub = SubView::List;
        Ok(())
    }

    fn key_confirm_complete(&mut self, key: KeyCode, proj_idx: usize) -> Result<()> {
        if key == KeyCode::Char('y') || key == KeyCode::Char('Y') {
            let proj_data = self
                .projects
                .get(proj_idx)
                .map(|p| (p.name.clone(), p.path.clone()));
            if let Some((name, path)) = proj_data {
                if path.join("v1").exists() {
                    self.notify(format!(
                        "{name} already has v1/ — use versioning-init for v2"
                    ));
                } else {
                    match orrch_core::package_as_v1(&path) {
                        Ok(()) => {
                            self.reload_projects();
                            self.notify(format!("{name} → v1/ (now in Production)"));
                        }
                        Err(e) => self.notify(format!("Failed: {e}")),
                    }
                }
            }
        }
        self.sub = SubView::List;
        Ok(())
    }

    pub fn retrospect_stats_for(
        &mut self,
        project_dir: &str,
    ) -> Option<orrch_retrospect::store::StoreStats> {
        self.error_stores.get_mut(project_dir).map(|s| s.stats())
    }

    fn key_workflow_picker(&mut self, key: KeyCode) -> Result<()> {
        match key {
            // OPT-004: Left also exits the picker.
            KeyCode::Left => {
                self.sub = SubView::List;
            }
            KeyCode::Up => {
                if self.workflow_picker_idx == 0 {
                    // OPT-004: Up at top → exit picker
                    self.sub = SubView::List;
                } else {
                    self.workflow_picker_idx -= 1;
                }
            }
            KeyCode::Down => {
                if self.workflow_picker_idx + 1 < self.workflow_choices.len() {
                    self.workflow_picker_idx += 1;
                }
            }
            KeyCode::Enter => {
                if let Some((script, display)) =
                    self.workflow_choices.get(self.workflow_picker_idx).cloned()
                {
                    if let Some(pidx) = self.selected_project_index() {
                        let path = self.projects[pidx].path.clone();
                        let name = self.projects[pidx].name.clone();
                        match orrch_core::windows::spawn_workflow(
                            &path,
                            &script,
                            "continue development",
                        ) {
                            Ok(window) => {
                                self.notify(format!("{name}: {display} → tmux:{window}"));
                            }
                            Err(e) => {
                                self.notify(format!("{name}: workflow failed: {e}"));
                            }
                        }
                    } else {
                        self.notify("No project selected".into());
                    }
                }
                self.sub = SubView::List;
            }
            KeyCode::Esc => {
                self.sub = SubView::List;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Scan projects for versioned releases (v1/, v2/, etc.)
/// Scan for release versions. v1 = first stable release. Higher = in development.
/// Only v1 (or explicitly tagged releases) appear in production.
fn scan_production(projects: &[Project]) -> Vec<ProductionEntry> {
    let mut entries = Vec::new();
    for proj in projects {
        if proj.meta.version_dirs.is_empty() {
            continue;
        }
        if proj.meta.version_dirs.iter().any(|v| v == "v1") {
            let v1_path = proj.path.join("v1");
            if !v1_path.join(".orrnorelease").exists() {
                entries.push(ProductionEntry {
                    project_name: proj.name.clone(),
                    version: "v1".into(),
                    path: v1_path,
                    working: true,
                });
            }
        }
        // Future: check for .orrrelease marker files in higher versions
    }
    entries
}

/// Count KWin windows with "[orrchestrator]" in their title.
/// These are nvim editors from a previous orrchestrator session that survived.
fn count_orphaned_editor_windows() -> usize {
    // Use pgrep to find nvim processes whose command line includes [orrchestrator]
    let output = std::process::Command::new("pgrep")
        .args(["-f", r#"\[orrchestrator\]"#])
        .output();
    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).lines().count(),
        _ => 0,
    }
}

/// Spawn a Claude session to correct feedback routing based on user instructions.
fn spawn_correction_processor(
    correction: &str,
    packages: &[CommitPackage],
    projects_dir: &Path,
) -> anyhow::Result<String> {
    let feedback_dir = projects_dir.join(".feedback");
    std::fs::create_dir_all(&feedback_dir)?;

    let mut context = String::new();
    for pkg in packages {
        context.push_str(&format!(
            "\n### Project: {}\n{}\n",
            pkg.project_name, pkg.entry_full
        ));
    }

    let prompt_path = feedback_dir.join(".correction-prompt.md");
    std::fs::write(
        &prompt_path,
        format!(
            "Correct feedback routing. Current pending entries:\n{context}\n\nUser correction: {correction}\n\n\
         Find 'Executed: pending' entries in project instructions_inbox.md files, apply corrections. \
         Do NOT touch entries without 'Executed: pending'. Do NOT create new project directories.",
        ),
    )?;

    let cmd = format!(
        "cd {} && prompt=$(cat {}) && claude --dangerously-skip-permissions \"$prompt\" && rm -f {}",
        projects_dir.display(),
        prompt_path.display(),
        prompt_path.display(),
    );

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    orrch_core::windows::spawn_in_category(
        orrch_core::windows::SessionCategory::Proc,
        &format!("fix-{}", ts % 100000),
        &cmd,
    )
}

/// Kill an existing tmux session if it exists, then create a new one running a script.
/// Returns Ok(()) on success.
#[allow(dead_code)]
fn tmux_spawn_session(session_name: &str, runner_path: &Path) -> anyhow::Result<()> {
    // Kill any existing session with this name (prevents "duplicate session" errors)
    let _ = std::process::Command::new("tmux")
        .args(["kill-session", "-t", session_name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let status = std::process::Command::new("tmux")
        .args(["new-session", "-d", "-s", session_name])
        .arg("bash")
        .arg(runner_path.to_string_lossy().as_ref())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => anyhow::bail!("tmux exited with {}", s),
        Err(e) => anyhow::bail!("Failed to run tmux: {e}"),
    }
}

fn default_projects_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("projects")
}

/// Task 31: build a prominent header block that's prepended to new library
/// items created via the "AI-assisted" flow (Shift+N in Design > Workforce).
/// This block is what the user sees on open in nvim — they fill in the intent,
/// save, and then a follow-up slice will hand the file to a Claude session.
fn ai_assistance_header(kind_label: &str) -> String {
    format!(
        "<!--\n\
         ═══════════════════════════════════════════════════════════════════\n\
         AI-ASSISTED CREATION (new {kind_label})\n\
         ═══════════════════════════════════════════════════════════════════\n\n\
         This file was created via Shift+N in Design > Workforce. Claude\n\
         will help you expand this into a complete {kind_label} definition.\n\n\
         STEP 1 — Describe your intent below (replace the placeholder):\n\n\
         WHAT IT DOES:\n    <one-line summary>\n\n\
         WHO USES IT:\n    <which agent role(s) invoke this>\n\n\
         INPUTS:\n    <what the agent passes in>\n\n\
         OUTPUTS:\n    <what the agent gets back>\n\n\
         CONSTRAINTS / NOTES:\n    <anything special — time limits, \n\
         deterministic vs judgement, tool access, etc.>\n\n\
         STEP 2 — Save & quit. The file will be routed to a Claude session\n\
         (in a follow-up slice) that expands your intent into the full\n\
         structured markdown body below.\n\n\
         STEP 3 — Review Claude's draft, edit as needed, save again.\n\
         ═══════════════════════════════════════════════════════════════════\n\
         -->",
    )
}

/// Scan a directory for .md files and return (title, path) pairs.
///
/// Name precedence: (a) YAML frontmatter `name:` field, (b) first `# Heading`,
/// (c) first `## Heading`, (d) filename stem.
fn scan_md_dir(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "md") {
                let name = if let Ok(content) = std::fs::read_to_string(&path) {
                    extract_md_name(&content).unwrap_or_else(|| {
                        path.file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    })
                } else {
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string()
                };
                items.push((name, path));
            }
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items
}

/// Expand a dispatch skill from orrchestrator's own `library/skills/` into prompt
/// text (frontmatter stripped, `$ARGUMENTS` substituted). orrchestrator governs
/// only the sessions it spawns, so the workflow travels in the prompt rather than
/// as a globally registered slash command.
fn expand_dispatch_skill(skill: &str, args: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../library/skills")
        .join(format!("{skill}.md"));
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let body = match text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")) {
                Some((_, body)) => body,
                None => text.as_str(),
            };
            body.replace("$ARGUMENTS", args)
        }
        Err(_) => format!("Run the `{skill}` workflow. Arguments: {args}"),
    }
}


/// Variant of `scan_md_dir` that filters out skills tagged `internal: true`
/// in YAML frontmatter or matching the auto-served harness patterns
/// (agent-*, develop-feature, develop-aio). These skills are auto-created to
/// serve orrchestrator harness instructions over MCP and should not appear
/// in the user-facing Library > Skills menu — the user interacts with them
/// via the Workforce > Agents/Teams/Workflows tabs.
pub fn scan_skills_dir_filtered(dir: &Path) -> Vec<(String, PathBuf)> {
    scan_md_dir(dir)
        .into_iter()
        .filter(|(_, path)| !is_internal_skill_path(path))
        .collect()
}

/// True if the skill at `path` should be hidden from the user-facing skills
/// menu. Checks YAML frontmatter `internal: true` first; falls back to a
/// stem-pattern match for back-compat.
fn is_internal_skill_path(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    // Pattern fallback — covers files that haven't yet had `internal: true`
    // appended to their frontmatter.
    if stem.starts_with("agent-") || stem == "develop-feature" || stem == "develop-aio" {
        return true;
    }
    // Frontmatter check
    if let Ok(content) = std::fs::read_to_string(path) {
        let trimmed = content.trim_start();
        if trimmed.starts_with("---") {
            let after_first = &trimmed[3..].trim_start_matches(['\r', '\n']);
            if let Some(end) = after_first.find("\n---") {
                let frontmatter = &after_first[..end];
                for line in frontmatter.lines() {
                    let stripped = line.trim();
                    if let Some(rest) = stripped.strip_prefix("internal:") {
                        return rest.trim().eq_ignore_ascii_case("true");
                    }
                }
            }
        }
    }
    false
}

/// Extract a display name from markdown content.
///
/// Precedence: (a) YAML frontmatter `name:` field, (b) first `# Heading`,
/// (c) first `## Heading`, (d) None (caller falls back to filename).
fn extract_md_name(content: &str) -> Option<String> {
    // Phase 1: check YAML frontmatter for `name:` field
    let trimmed = content.trim_start();
    if trimmed.starts_with("---") {
        let after_first = &trimmed[3..].trim_start_matches(['\r', '\n']);
        if let Some(end) = after_first.find("\n---") {
            let frontmatter = &after_first[..end];
            for line in frontmatter.lines() {
                let stripped = line.trim();
                if let Some(rest) = stripped.strip_prefix("name:") {
                    let val = rest.trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }

    // Phase 2: scan body for headings (# then ##)
    let mut h1: Option<String> = None;
    let mut h2: Option<String> = None;
    for line in content.lines() {
        let t = line.trim();
        if h1.is_none()
            && let Some(h) = t.strip_prefix("# ")
            && !h.starts_with('#')
        {
            let heading = h.trim();
            if !heading.is_empty() {
                h1 = Some(heading.to_string());
            }
        }
        if h2.is_none()
            && let Some(h) = t.strip_prefix("## ")
            && !h.starts_with('#')
        {
            let heading = h.trim();
            if !heading.is_empty() {
                h2 = Some(heading.to_string());
            }
        }
        if h1.is_some() {
            break;
        } // h1 is best, stop early
    }

    h1.or(h2)
}

/// Spawn a hidden tmux session that runs Claude to process feedback.
///
/// Claude reads the raw feedback text and runs the /interpret-user-instructions
/// pipeline: analyze → generate optimized prompts → route to project instructions_inbox.md files.
/// The prompt is written to a temp file to avoid shell escaping issues.
/// Spawn a Claude Code session to process a feedback file.
///
/// Simply runs: claude --dangerously-skip-permissions "/interpret-user-instructions <filepath>"
/// Claude's own CLAUDE.md defines the full pipeline.
fn spawn_feedback_processor(
    _feedback_text: &str,
    _target_projects: &[String],
    projects_dir: &Path,
    _fb_type: orrch_core::FeedbackType,
    feedback_file: &Path,
) -> anyhow::Result<String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let window_name = format!("fb-{}", ts % 100000);
    let file_path = feedback_file.to_string_lossy();
    let projects_dir_str = projects_dir.to_string_lossy();

    let cmd = format!(
        "cd {} && claude --dangerously-skip-permissions '/interpret-user-instructions {}'",
        projects_dir_str, file_path,
    );

    let name = orrch_core::windows::spawn_in_category(
        orrch_core::windows::SessionCategory::Proc,
        &window_name,
        &cmd,
    )?;
    Ok(name)
}

/// OPT-014: Convert a snake/kebab-case filename stem into a human-readable
/// Title Case name (e.g. `project_manager` → `Project Manager`).
fn title_case_from_stem(stem: &str) -> String {
    stem.split(['_', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// OPT-014: Rewrite the `name:` YAML frontmatter field in a markdown file.
/// Best-effort: expects the standard `---` delimited frontmatter used across
/// agent / workforce / operation markdown in this repo. Returns Ok(()) even
/// if no `name:` field is found — it just becomes a no-op.
fn update_frontmatter_name(path: &std::path::Path, new_name: &str) -> std::io::Result<()> {
    let content = std::fs::read_to_string(path)?;
    // Only touch files that start with a frontmatter block.
    if !content.starts_with("---\n") && !content.starts_with("---\r\n") {
        return Ok(());
    }
    let mut out = String::with_capacity(content.len());
    let mut in_frontmatter = false;
    let mut fm_opened = false;
    let mut replaced = false;
    for (i, line) in content.lines().enumerate() {
        if i == 0 && line.trim() == "---" {
            in_frontmatter = true;
            fm_opened = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_frontmatter && line.trim() == "---" {
            in_frontmatter = false;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_frontmatter && !replaced {
            // Match `name:` at the top level (no indentation).
            if let Some(rest) = line.strip_prefix("name:") {
                // Preserve nothing fancy — normalize to a single-line value.
                let _ = rest; // discard old value
                out.push_str(&format!("name: {new_name}\n"));
                replaced = true;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !fm_opened {
        return Ok(());
    }
    std::fs::write(path, out)
}

/// OPT-014: After an agent file has been renamed on disk, propagate the
/// display-name change to (a) the agent's own `name:` field and (b) any
/// `Agent Profile` column entries in workforce markdown files.
///
/// This is best-effort string substitution on pipe-delimited markdown tables
/// and assumes the standard schema used in `workforces/*.md` (a `| Agent |
/// Agent Profile | ...` table). Workforces with custom table layouts may need
/// a manual pass.
fn update_agent_cross_references(
    new_agent_path: &std::path::Path,
    old_display_name: &str,
    new_display_name: &str,
    projects_dir: &std::path::Path,
) -> std::io::Result<()> {
    // 1. Update the agent file's own `name:` frontmatter.
    update_frontmatter_name(new_agent_path, new_display_name)?;

    if old_display_name == new_display_name {
        return Ok(());
    }

    // 2. Rewrite `Agent Profile` cells in all workforce markdown files.
    let workforces_dir = projects_dir.join("orrchestrator").join("workforces");
    let entries = match std::fs::read_dir(&workforces_dir) {
        Ok(e) => e,
        Err(_) => return Ok(()), // no workforces dir; nothing to do
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "md") {
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // Rewrite only pipe-table cells whose trimmed text exactly matches
            // `old_display_name`. This avoids clobbering prose or descriptions
            // that happen to mention the agent name.
            let mut changed = false;
            let rewritten: String = content
                .lines()
                .map(|line| {
                    if !line.contains('|') {
                        return line.to_string();
                    }
                    let cells: Vec<&str> = line.split('|').collect();
                    let new_cells: Vec<String> = cells
                        .iter()
                        .map(|c| {
                            if c.trim() == old_display_name {
                                changed = true;
                                // Preserve any leading/trailing spaces inside the cell.
                                let leading_ws: String =
                                    c.chars().take_while(|ch| ch.is_whitespace()).collect();
                                let trailing_ws: String = c
                                    .chars()
                                    .rev()
                                    .take_while(|ch| ch.is_whitespace())
                                    .collect::<String>()
                                    .chars()
                                    .rev()
                                    .collect();
                                format!("{leading_ws}{new_display_name}{trailing_ws}")
                            } else {
                                c.to_string()
                            }
                        })
                        .collect();
                    new_cells.join("|")
                })
                .collect::<Vec<_>>()
                .join("\n");
            if changed {
                // Preserve trailing newline if the original had one.
                let final_content = if content.ends_with('\n') && !rewritten.ends_with('\n') {
                    format!("{rewritten}\n")
                } else {
                    rewritten
                };
                std::fs::write(&path, final_content)?;
            }
        }
    }
    Ok(())
}

/// Detect which KWin output orrchestrator is currently running on.
/// Uses the active output at startup (orrchestrator should be the focused window).
fn detect_current_output() -> Option<String> {
    let out = std::process::Command::new("qdbus")
        .args(["org.kde.KWin", "/KWin", "org.kde.KWin.activeOutputName"])
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(test)]
mod app_tests {
    use super::*;

    #[test]
    fn skill_filter_excludes_internal_and_pattern_matched() {
        // Use the live library/skills directory if available, otherwise skip.
        let library = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("library").join("skills"));
        let Some(skills_dir) = library else { return };
        if !skills_dir.exists() {
            return;
        }
        let filtered = scan_skills_dir_filtered(&skills_dir);
        let names: Vec<&str> = filtered
            .iter()
            .map(|(_, p)| p.file_stem().and_then(|s| s.to_str()).unwrap_or(""))
            .collect();
        // T8 acceptance: agent-pm and develop-feature must NOT appear.
        assert!(
            !names.contains(&"agent-pm"),
            "agent-pm should be filtered; got: {names:?}"
        );
        assert!(
            !names.contains(&"develop-feature"),
            "develop-feature should be filtered; got: {names:?}"
        );
        assert!(
            !names.contains(&"develop-aio"),
            "develop-aio should be filtered; got: {names:?}"
        );
        // Non-internal skills (e.g. release, scope) MUST still appear.
        // Only assert positive presence if those skills exist on disk.
        for expected in ["release", "scope"] {
            if skills_dir.join(format!("{expected}.md")).exists() {
                assert!(
                    names.contains(&expected),
                    "non-internal '{expected}' skill must still appear; got: {names:?}"
                );
            }
        }
    }

    #[test]
    fn tmux_spec_for_arrow_keys() {
        let spec = key_to_tmux_spec(KeyCode::Up, KeyModifiers::NONE).unwrap();
        assert_eq!(spec, "Up");
        let spec = key_to_tmux_spec(KeyCode::Right, KeyModifiers::NONE).unwrap();
        assert_eq!(spec, "Right");
    }

    #[test]
    fn tmux_spec_for_ctrl_letter() {
        let spec = key_to_tmux_spec(KeyCode::Char('c'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(spec, "C-c");
        // Uppercase letter under Ctrl should still send lowercase form.
        let spec = key_to_tmux_spec(KeyCode::Char('C'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(spec, "C-c");
    }

    #[test]
    fn tmux_spec_for_alt_combos() {
        let spec = key_to_tmux_spec(KeyCode::Char('x'), KeyModifiers::ALT).unwrap();
        assert_eq!(
            spec, "LITERAL:x",
            "alt+printable still goes literal — tmux uses M- prefix only with named keys via send-keys"
        );
        let spec = key_to_tmux_spec(KeyCode::Up, KeyModifiers::ALT).unwrap();
        assert_eq!(spec, "M-Up");
    }

    #[test]
    fn tmux_spec_for_special_keys() {
        assert_eq!(
            key_to_tmux_spec(KeyCode::Enter, KeyModifiers::NONE).unwrap(),
            "Enter"
        );
        assert_eq!(
            key_to_tmux_spec(KeyCode::Tab, KeyModifiers::NONE).unwrap(),
            "Tab"
        );
        assert_eq!(
            key_to_tmux_spec(KeyCode::Backspace, KeyModifiers::NONE).unwrap(),
            "BSpace"
        );
        assert_eq!(
            key_to_tmux_spec(KeyCode::Esc, KeyModifiers::NONE).unwrap(),
            "Escape"
        );
        assert_eq!(
            key_to_tmux_spec(KeyCode::F(5), KeyModifiers::NONE).unwrap(),
            "F5"
        );
        assert_eq!(
            key_to_tmux_spec(KeyCode::PageUp, KeyModifiers::NONE).unwrap(),
            "PPage"
        );
    }

    #[test]
    fn tmux_spec_for_printable_char() {
        let spec = key_to_tmux_spec(KeyCode::Char('a'), KeyModifiers::NONE).unwrap();
        assert_eq!(spec, "LITERAL:a");
        let spec = key_to_tmux_spec(KeyCode::Char('A'), KeyModifiers::SHIFT).unwrap();
        assert_eq!(spec, "LITERAL:A");
        let spec = key_to_tmux_spec(KeyCode::Char('~'), KeyModifiers::NONE).unwrap();
        assert_eq!(
            spec, "LITERAL:~",
            "tilde must go through -l mode to avoid tmux interpretation"
        );
    }

    #[test]
    fn ai_assistance_header_contains_kind_label() {
        let h = ai_assistance_header("Skill");
        assert!(h.contains("Skill"), "header should mention the kind label");
        assert!(h.contains("AI-ASSISTED CREATION"));
        assert!(h.contains("STEP 1"));
        assert!(h.contains("STEP 2"));
        assert!(h.contains("STEP 3"));
    }

    #[test]
    fn ai_assistance_header_is_commented_out() {
        // Header must be a Markdown HTML comment so it doesn't interfere
        // with parsers that scan for the first "## " heading, frontmatter, etc.
        let h = ai_assistance_header("Agent");
        assert!(h.trim_start().starts_with("<!--"));
        assert!(h.trim_end().ends_with("-->"));
    }

    /// Smoke test for the orrch_webedit re-export wiring (PLAN item 37).
    /// Doesn't construct a full `App` (which would scan the projects dir on
    /// disk and is slow/flaky in CI). Instead it exercises the re-exported
    /// `launch_webedit_server` to confirm:
    ///   1. the symbol is reachable through `crate::launch_webedit_server`,
    ///   2. the returned handle exposes a `127.0.0.1:` URL,
    ///   3. dropping the handle cleanly stops the server thread.
    #[test]
    fn launch_webedit_server_reexport_starts_server() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handle =
            crate::launch_webedit_server(tmp.path().to_path_buf(), 0).expect("server starts");
        let url = handle.url();
        assert!(
            url.starts_with("http://127.0.0.1:"),
            "expected localhost URL, got {url}"
        );
        // Drop happens at end of scope; the server thread will join cleanly.
    }

    // ─── OPT-014: rename helper regression tests ──────────────────────────

    #[test]
    fn title_case_from_stem_snake_and_kebab() {
        assert_eq!(
            super::title_case_from_stem("project_manager"),
            "Project Manager"
        );
        assert_eq!(super::title_case_from_stem("ui-designer"), "Ui Designer");
        assert_eq!(super::title_case_from_stem("solo"), "Solo");
        assert_eq!(super::title_case_from_stem(""), "");
        assert_eq!(
            super::title_case_from_stem("__leading_underscore"),
            "Leading Underscore"
        );
    }

    #[test]
    fn update_frontmatter_name_rewrites_name_field() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("agent.md");
        let original = "---\nname: Old Name\nrole: Foo\n---\n\nbody text\n";
        std::fs::write(&path, original).unwrap();
        super::update_frontmatter_name(&path, "New Name").expect("rewrite ok");
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("name: New Name"),
            "expected new name, got:\n{after}"
        );
        assert!(!after.contains("name: Old Name"));
        assert!(after.contains("role: Foo"));
        assert!(after.contains("body text"));
    }

    #[test]
    fn update_frontmatter_name_noop_without_frontmatter() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("plain.md");
        let original = "# Plain markdown\n\nname: not-frontmatter\n";
        std::fs::write(&path, original).unwrap();
        super::update_frontmatter_name(&path, "Whatever").expect("noop ok");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn update_agent_cross_references_rewrites_workforce_tables() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let projects_dir = tmp.path().to_path_buf();
        let orrch = projects_dir.join("orrchestrator");
        std::fs::create_dir_all(orrch.join("workforces")).unwrap();
        std::fs::create_dir_all(orrch.join("agents")).unwrap();

        // New agent file (already renamed on disk) with the OLD name: still in it.
        let agent_path = orrch.join("agents").join("foo_bar.md");
        std::fs::write(
            &agent_path,
            "---\nname: Old Agent\nrole: Test\n---\n\nbody\n",
        )
        .unwrap();

        // Workforce that references the old agent name.
        let wf_path = orrch.join("workforces").join("test_team.md");
        let wf_content = "\
---
name: Test Team
---

## Agents

| ID | Agent Profile | User-Facing |
|----|---------------|-------------|
| a1 | Old Agent | yes |
| a2 | Other Person | no |

A sentence mentioning Old Agent in prose should be left alone.
";
        std::fs::write(&wf_path, wf_content).unwrap();

        super::update_agent_cross_references(&agent_path, "Old Agent", "Foo Bar", &projects_dir)
            .expect("cross-ref ok");

        // Agent file's `name:` is rewritten.
        let agent_after = std::fs::read_to_string(&agent_path).unwrap();
        assert!(
            agent_after.contains("name: Foo Bar"),
            "agent name: not rewritten:\n{agent_after}"
        );

        // Workforce table cell is rewritten, prose line is NOT.
        let wf_after = std::fs::read_to_string(&wf_path).unwrap();
        assert!(
            wf_after.contains("| a1 | Foo Bar | yes |"),
            "table cell not rewritten:\n{wf_after}"
        );
        assert!(
            wf_after.contains("| a2 | Other Person | no |"),
            "unrelated row clobbered:\n{wf_after}"
        );
        assert!(
            wf_after.contains("A sentence mentioning Old Agent in prose"),
            "prose mention of Old Agent should not be rewritten:\n{wf_after}",
        );
    }
}
