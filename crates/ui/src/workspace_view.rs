//! Main application shell: title bar, object explorer, dock area and status bar.
//!
//! The workspace owns the shared [`ConnectionManager`] so the explorer and every SQL console see
//! the same sessions: closing a console tab releases its lease, closing the explorer window only
//! hides it, and quitting the app disconnects every live session once.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anvil_core::{
    AgentFocus, CollectionType, ConnectionProfile, CoreResult, DiagramScope, Environment,
    LogTarget, ProviderRegistry, ResourceKind, ResourceRef, ServiceKind, TableRef,
};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::dock::{
    BasePanelView, DockArea, DockEvent, DockLayout, DockPlacement, NodeId, PaneRef, PanelId,
    panel_handle,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, TitleBar,
    WindowExt as _, h_flex, try_parse_color, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use uuid::Uuid;

use crate::NewQueryConsole;
use crate::connections::{ConnectionEvent, ConnectionManager};
use crate::consoles::ConsoleRegistry;
use crate::copilot::{CopilotEvent, CopilotPanel};
use crate::dialogs;
use crate::env_style;
use crate::explorer::{ExplorerEvent, ObjectExplorer};
use crate::icons::{Lucide, brand, service_brand_icon};
use crate::islands;
use crate::motion::fade_slide_in;
use crate::panels::sql_panel::{SqlPanel, SqlResultIslandView};
use crate::panels::{
    BucketPanel, BucketPanelEvent, CiCdPanel, CiCdPanelEvent, ConnectionPanel,
    ConnectionPanelEvent, DiagramPanel, DiagramPanelEvent, KvPanel, KvPanelEvent, LogPanel,
    LogSource, MongoPanel, MongoPanelEvent, QueuePanel, QueuePanelEvent, ResourcePanel,
    ResourcePanelEvent, SqlPanelEvent,
};
use crate::runtime;
use crate::session::{
    LoadOutcome, OpenedTableSource, ResultSplitOrientation, SESSION_VERSION, SavedCopilot,
    SavedSidebar, SavedTab, SavedWindow, SessionStore, SharedSessionStore, WorkspaceSession,
    restore_plan,
};
use crate::state::{AppServices, ProfilesEvent, ProfilesModel, StatusMessage};
use crate::status_bar::StatusBarView;
use crate::theme;

gpui_kit::actions!(
    anvil,
    [
        NewConnection,
        ToggleTheme,
        ToggleSidebar,
        ToggleCopilot,
        CloseActiveTab,
        ForceCloseActiveTab
    ]
);

/// Default width of the object explorer sidebar.
const SIDEBAR_DEFAULT_WIDTH: Pixels = px(272.);

/// Lower bound the explorer can be dragged to.
const SIDEBAR_MIN_WIDTH: Pixels = px(80.);

/// Upper bound the explorer can be dragged to.
const SIDEBAR_MAX_WIDTH: Pixels = px(700.);

/// Default width of the right-side Copilot island.
const COPILOT_DEFAULT_WIDTH: Pixels = px(400.);

/// Lower bound the Copilot island can be dragged to.
const COPILOT_MIN_WIDTH: Pixels = px(280.);

/// Upper bound the Copilot island can be dragged to.
const COPILOT_MAX_WIDTH: Pixels = px(700.);

/// Duration of the explorer sidebar collapse/expand width animation.
const SIDEBAR_TOGGLE_ANIMATION: Duration = Duration::from_millis(200);

/// Duration of the Copilot island open/close width animation.
const COPILOT_TOGGLE_ANIMATION: Duration = Duration::from_millis(200);

/// How long quitting waits for the live sessions to disconnect before the I/O runtime is shut
/// down. A provider that cannot close within this window is abandoned to the runtime shutdown.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Quiet period after a workspace change before the session snapshot is written in the background.
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(750);

/// Direction of the in-flight Copilot island width animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopilotAnim {
    /// Sliding the Copilot island in from zero width to `copilot_width`.
    Opening,
    /// Sliding the Copilot island out from `copilot_width` to zero width.
    Closing,
}

/// Lifecycle of workspace session persistence for this view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionPhase {
    /// No session store is installed, or the saved document is from a newer version or unreadable.
    Disabled,
    /// Profiles and the saved session are still loading; nothing may be written yet.
    Waiting,
    /// Restore finished; layout and panel changes are persisted.
    Active,
}

/// Clamps a persisted or dragged sidebar width to the supported range.
fn clamp_sidebar_width(width: Pixels) -> Pixels {
    let raw = width.as_f32();
    if !raw.is_finite() {
        return SIDEBAR_DEFAULT_WIDTH;
    }
    px(raw.clamp(SIDEBAR_MIN_WIDTH.as_f32(), SIDEBAR_MAX_WIDTH.as_f32()))
}

/// Clamps a persisted or dragged Copilot island width to the supported range.
fn clamp_copilot_width(width: Pixels) -> Pixels {
    let raw = width.as_f32();
    if !raw.is_finite() {
        return COPILOT_DEFAULT_WIDTH;
    }
    px(raw.clamp(COPILOT_MIN_WIDTH.as_f32(), COPILOT_MAX_WIDTH.as_f32()))
}

fn default_theme_export_dir() -> PathBuf {
    let Some(dirs) = directories::UserDirs::new() else {
        return PathBuf::from(".");
    };
    dirs.download_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs.home_dir().to_path_buf())
}

fn theme_menu_item(entry: theme::ThemeEntry, active: bool) -> PopupMenuItem {
    let id = entry.id;
    let name = entry.name;
    let accessibility_label = name.clone();
    let swatches = entry
        .swatches
        .iter()
        .filter_map(|hex| try_parse_color(hex).ok())
        .collect::<Vec<_>>();
    PopupMenuItem::element(move |_, cx| {
        let theme = cx.theme();
        h_flex().gap_2().items_center().child(
            h_flex()
                .gap_0p5()
                .items_center()
                .children(swatches.iter().copied().map(|color| {
                    div()
                        .size(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .bg(color)
                }))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(name.clone()),
                ),
        )
    })
    .accessibility_label(accessibility_label)
    .checked(active)
    .on_click(move |_, window, cx| {
        let _ = theme::apply_theme(&id, Some(window), cx);
    })
}

/// Awaits `work` unless `deadline` completes first.
///
/// The future is dropped when the deadline wins, which only stops the waiting: the disconnects
/// themselves keep running on the I/O runtime until it is shut down.
async fn wait_until(work: impl Future<Output = ()>, deadline: gpui_kit::Task<()>) {
    let mut work = pin!(work);
    let mut deadline = pin!(deadline);
    poll_fn(move |cx| {
        if work.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        deadline.as_mut().poll(cx).map(|()| ())
    })
    .await;
}

/// Whether a service kind is served by the SQL console rather than the generic summary panel.
pub fn is_sql_kind(kind: ServiceKind) -> bool {
    matches!(kind, ServiceKind::Postgres)
}

/// Which panel flavor serves one service kind when its provider is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelFlavor {
    /// Read-only summary panel.
    Generic,
    /// SQL console.
    Sql,
    /// Key/value browser.
    Kv,
    /// Queue and exchange browser.
    Queue,
    /// Object storage browser.
    Bucket,
    /// CI/CD job browser.
    CiCd,
    /// MongoDB collection browser.
    Document,
}

/// Panel flavor for `kind`, falling back to the generic panel without a provider.
///
/// Keeping this decision in one pure function means an unregistered Redis/RabbitMQ/S3
/// provider cannot open a domain panel whose capability calls would immediately fail.
pub(crate) fn panel_flavor_for(kind: ServiceKind, provider_registered: bool) -> PanelFlavor {
    if !provider_registered {
        return PanelFlavor::Generic;
    }
    match kind {
        ServiceKind::Postgres
        | ServiceKind::Mssql
        | ServiceKind::Sqlite
        | ServiceKind::Csv
        | ServiceKind::Firebird => PanelFlavor::Sql,
        ServiceKind::Redis => PanelFlavor::Kv,
        ServiceKind::RabbitMq => PanelFlavor::Queue,
        ServiceKind::S3 => PanelFlavor::Bucket,
        ServiceKind::MongoDb => PanelFlavor::Document,
        ServiceKind::Nats | ServiceKind::Mqtt => PanelFlavor::Queue,
        _ => PanelFlavor::Generic,
    }
}

/// Panel flavor serving `profile` with the providers registered in the application.
fn panel_flavor(profile: &ConnectionProfile, providers: &ProviderRegistry) -> PanelFlavor {
    panel_flavor_for(profile.kind, providers.supports(profile.kind))
}

/// What explorer inspection of one resource should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRoute {
    /// Focus the key/value browser on one Redis database index.
    KvDatabase(u32),
    /// Focus the queue browser on one virtual host.
    QueueVHost(String),
    /// Focus the bucket browser on one bucket.
    Bucket(String),
    /// Focus the CI/CD browser on one job, as a full folder path.
    CiCdJob(String),
    /// Open the YAML / Describe resource viewer.
    Resource,
}

/// Routes inspection of `reference` for a connection served by `flavor`.
///
/// Only provider-specific resource labels are routed to a domain panel; anything else (every
/// Kubernetes kind, and labels a future provider introduces) keeps the generic resource viewer.
pub fn route_resource(flavor: PanelFlavor, reference: &ResourceRef) -> ResourceRoute {
    let ResourceKind::Other(label) = &reference.kind else {
        return ResourceRoute::Resource;
    };
    match (flavor, label.as_str()) {
        (PanelFlavor::Kv, "Database") => {
            // The Redis explorer lists logical databases as `db0`, `db1`, ... .
            let name = reference.name.trim();
            let index = name
                .strip_prefix("db")
                .unwrap_or(name)
                .parse::<u32>()
                .unwrap_or(0);
            ResourceRoute::KvDatabase(index)
        }
        (PanelFlavor::Queue, "VHost") => {
            let vhost = reference.name.trim();
            ResourceRoute::QueueVHost(if vhost.is_empty() {
                "/".to_string()
            } else {
                vhost.to_string()
            })
        }
        (PanelFlavor::Bucket, "Bucket") => ResourceRoute::Bucket(reference.name.clone()),
        (PanelFlavor::CiCd, "Job") => {
            let job = match &reference.namespace {
                Some(namespace) if !namespace.trim().is_empty() => {
                    format!("{}/{}", namespace.trim(), reference.name.trim())
                }
                _ => reference.name.clone(),
            };
            ResourceRoute::CiCdJob(job)
        }
        _ => ResourceRoute::Resource,
    }
}

/// Whether two snapshots of the same profile describe a different live session.
///
/// Presentation fields (name, environment, tags) never force a reconnect; only the values the
/// provider was configured with do.
fn connection_parameters_changed(left: &ConnectionProfile, right: &ConnectionProfile) -> bool {
    left.kind != right.kind
        || left.host != right.host
        || left.port != right.port
        || left.database != right.database
        || left.auth_source != right.auth_source
        || left.auth != right.auth
        || left.tls != right.tls
        || left.read_only != right.read_only
}

/// Stable map key of one log target.
fn log_key(connection_id: Uuid, target: &LogTarget) -> String {
    format!(
        "{connection_id}|{}|{}|{}|{}",
        target
            .kind
            .as_ref()
            .map(ResourceKind::label)
            .unwrap_or_default(),
        target.namespace.as_deref().unwrap_or_default(),
        target.name,
        target.container.as_deref().unwrap_or_default()
    )
}

/// Stable map key of one MongoDB collection tab: connection, database and collection.
fn mongo_key(connection_id: Uuid, database: Option<&str>, collection: Option<&str>) -> String {
    format!(
        "{connection_id}|{}|{}",
        database.unwrap_or_default(),
        collection.unwrap_or_default()
    )
}

/// Maps a MongoDB collection kind from the explorer onto its core enum.
fn collection_type_from_kind(kind: &str) -> CollectionType {
    match kind.trim().to_ascii_lowercase().as_str() {
        "collection" => CollectionType::Collection,
        "view" => CollectionType::View,
        "timeseries" | "time_series" => CollectionType::TimeSeries,
        other => CollectionType::Other(other.to_string()),
    }
}

/// Stable map key of one ER diagram tab: connection, database and scope.
fn diagram_key(connection_id: Uuid, database: Option<&str>, scope: &DiagramScope) -> String {
    let database = database.unwrap_or_default();
    let scope_key = match scope {
        DiagramScope::Database => "database".to_string(),
        DiagramScope::Schema(schema) => format!("schema:{schema}"),
        DiagramScope::Table(table) => format!("table:{}::{}", table.schema, table.name),
        DiagramScope::Tables(ids) => {
            let mut ids = ids.clone();
            ids.sort();
            ids.dedup();
            let mut key = String::from("tables:");
            for table in &ids {
                key.push_str(&table.schema.len().to_string());
                key.push(':');
                key.push_str(&table.schema);
                key.push_str(&table.name.len().to_string());
                key.push(':');
                key.push_str(&table.name);
            }
            key
        }
    };
    format!("{connection_id}|{}:{database}|{scope_key}", database.len())
}

/// Stable map key of one inspected resource.
fn resource_key(connection_id: Uuid, reference: &ResourceRef) -> String {
    format!(
        "{connection_id}|{}|{}|{}",
        reference.kind.label(),
        reference.namespace.as_deref().unwrap_or_default(),
        reference.name
    )
}

/// Tab group currently holding `panel_id`, wherever the dock places it.
fn panel_group(area: &DockArea, panel_id: PanelId) -> Option<NodeId> {
    [
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Right,
        DockPlacement::Bottom,
    ]
    .into_iter()
    .filter_map(|placement| area.layout(placement))
    .find_map(|tree| tree.find_panel_node(panel_id))
}

/// First tab group in the center region, which is where a new panel would merge.
fn center_merge_group(area: &DockArea) -> Option<NodeId> {
    let tree = area.layout(DockPlacement::Center)?;
    let mut found = None;
    tree.root().walk(&mut |node| {
        if found.is_none() && matches!(node.kind(), PaneRef::Tabs { .. }) {
            found = Some(node.id());
        }
    });
    found
}

/// One open non-SQL connection tab, in whichever panel flavour its service kind needs.
enum OpenPanel {
    /// Read-only summary panel for non-SQL services without a domain panel.
    Generic(Entity<ConnectionPanel>),
    /// Key/value browser for Redis.
    Kv(Entity<KvPanel>),
    /// Queue and exchange browser for RabbitMQ.
    Queue(Entity<QueuePanel>),
    /// Object storage browser for MinIO.
    Bucket(Entity<BucketPanel>),
    /// CI/CD job browser.
    CiCd(Entity<CiCdPanel>),
    /// Live log stream of one pod, deployment or build target.
    Log(Entity<LogPanel>),
    /// YAML / Describe viewer of one cluster resource.
    Resource(Entity<ResourcePanel>),
    /// Interactive ER diagram tab.
    Diagram(Entity<DiagramPanel>),
    /// MongoDB collection browser tab.
    Mongo(Entity<MongoPanel>),
}

impl OpenPanel {
    fn entity_id(&self) -> EntityId {
        match self {
            Self::Generic(panel) => panel.entity_id(),
            Self::Kv(panel) => panel.entity_id(),
            Self::Queue(panel) => panel.entity_id(),
            Self::Bucket(panel) => panel.entity_id(),
            Self::CiCd(panel) => panel.entity_id(),
            Self::Log(panel) => panel.entity_id(),
            Self::Resource(panel) => panel.entity_id(),
            Self::Diagram(panel) => panel.entity_id(),
            Self::Mongo(panel) => panel.entity_id(),
        }
    }

    fn panel_view(&self) -> Arc<dyn BasePanelView> {
        match self {
            Self::Generic(panel) => panel_handle(panel.clone()),
            Self::Kv(panel) => panel_handle(panel.clone()),
            Self::Queue(panel) => panel_handle(panel.clone()),
            Self::Bucket(panel) => panel_handle(panel.clone()),
            Self::CiCd(panel) => panel_handle(panel.clone()),
            Self::Log(panel) => panel_handle(panel.clone()),
            Self::Resource(panel) => panel_handle(panel.clone()),
            Self::Diagram(panel) => panel_handle(panel.clone()),
            Self::Mongo(panel) => panel_handle(panel.clone()),
        }
    }

    /// Flavor of a connection tab; log, resource and diagram viewers are not connection tabs.
    fn flavor(&self) -> Option<PanelFlavor> {
        match self {
            Self::Generic(_) => Some(PanelFlavor::Generic),
            Self::Kv(_) => Some(PanelFlavor::Kv),
            Self::Queue(_) => Some(PanelFlavor::Queue),
            Self::Bucket(_) => Some(PanelFlavor::Bucket),
            Self::CiCd(_) => Some(PanelFlavor::CiCd),
            Self::Mongo(_) => Some(PanelFlavor::Document),
            Self::Log(_) | Self::Resource(_) | Self::Diagram(_) => None,
        }
    }
}

/// An open panel together with the subscription that drops it from the map when it closes.
///
/// Keeping the subscription next to the panel means closing a tab also unsubscribes from it,
/// instead of leaking one subscription per panel for the lifetime of the workspace.
struct OpenTab {
    panel: OpenPanel,
    _subscription: Option<Subscription>,
}

impl OpenTab {
    fn panel_id(&self) -> PanelId {
        PanelId::from(self.panel.entity_id())
    }
}

/// One open SQL console together with the subscription that forgets it when it closes.
struct ConsoleTab {
    panel: Entity<SqlPanel>,
    panel_id: PanelId,
    result_view: Entity<SqlResultIslandView>,
    _subscription: Subscription,
}

/// A connection and optional query that the visual verification mode should open on startup.
#[derive(Debug, Clone)]
struct DemoRequest {
    connection_name: String,
    sql: Option<String>,
    mongo_collection: Option<(String, String)>,
}

/// A demo log panel that still has to wait for its connection.
#[derive(Debug, Clone)]
struct DemoLogRequest {
    connection_name: String,
    namespace: String,
    pod_name: String,
    focus: bool,
}

/// Formats a routine-definition fetch failure as SQL comments so it can sit in a console.
fn routine_definition_error_comment(error: &str) -> String {
    let mut comment = String::from("-- Failed to load routine definition:");
    for line in error.lines() {
        comment.push_str("\n-- ");
        comment.push_str(line);
    }
    comment
}

/// The root view of the main window.
pub struct WorkspaceView {
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    explorer: Entity<ObjectExplorer>,
    status_bar: Entity<StatusBarView>,
    dock_area: Entity<DockArea>,
    /// Open SQL consoles with per-connection ordinals and MRU ordering.
    consoles: ConsoleRegistry<ConsoleTab>,
    connection_panels: HashMap<Uuid, OpenTab>,
    /// MongoDB collection tabs keyed by connection, database and collection.
    mongo_panels: HashMap<String, OpenTab>,
    /// Log tabs keyed by connection, target and container.
    log_panels: HashMap<String, OpenTab>,
    /// Resource viewer tabs keyed by connection and resource reference.
    resource_panels: HashMap<String, OpenTab>,
    /// ER diagram tabs keyed by connection, database and diagram scope.
    diagram_panels: HashMap<String, OpenTab>,
    /// Last profile snapshot the panel sync saw, used to detect deletions and edits.
    known_profiles: HashMap<Uuid, ConnectionProfile>,
    sidebar_collapsed: bool,
    sidebar_width: Pixels,
    sidebar_state: Entity<ResizableState>,
    /// Incremented on every user-triggered sidebar toggle to key one-shot width animations.
    sidebar_anim_seq: u64,
    /// True while the explorer is animating from the collapsed state back to `sidebar_width`.
    sidebar_animating_expand: bool,
    /// True while the explorer is animating from `sidebar_width` down to zero width.
    sidebar_animating_collapse: bool,
    copilot: Entity<CopilotPanel>,
    copilot_open: bool,
    copilot_width: Pixels,
    copilot_state: Entity<ResizableState>,
    /// Incremented on every Copilot toggle to key one-shot width animations and invalidate stale
    /// animation completion timers.
    copilot_anim_seq: u64,
    /// Direction of the active 200ms Copilot open/close animation, if any.
    copilot_animating: Option<CopilotAnim>,
    /// Where the SQL console result pane is docked relative to the editor.
    sql_result_orientation: ResultSplitOrientation,
    session_store: Option<Arc<SessionStore>>,
    session_phase: SessionPhase,
    loaded_session: Option<LoadOutcome>,
    window_bounds: Option<SavedWindow>,
    session_save_seq: Arc<AtomicU64>,
    last_saved_session: Arc<Mutex<Option<(u64, WorkspaceSession)>>>,
    session_save_task: Option<Task<()>>,
    demo_request: Option<DemoRequest>,
    demo_log_request: Option<DemoLogRequest>,
    /// Connection the demo SQL console was opened on, so a later log tab can hand focus back.
    demo_sql_connection: Option<Uuid>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

fn open_external_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

impl WorkspaceView {
    /// Builds the shell and its global services.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = cx.new(|_| ProfilesModel::default());
        let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
        profiles.update(cx, |model, cx| model.reload(cx));

        let session_store = cx
            .try_global::<SharedSessionStore>()
            .map(|shared| shared.0.clone());
        let session_phase = if session_store.is_some() {
            SessionPhase::Waiting
        } else {
            SessionPhase::Disabled
        };
        let session_save_seq = Arc::new(AtomicU64::new(0));
        let last_saved_session: Arc<Mutex<Option<(u64, WorkspaceSession)>>> =
            Arc::new(Mutex::new(None));
        let window_bounds = Some(SavedWindow::from_window_bounds(window.window_bounds()));

        let explorer =
            cx.new(|cx| ObjectExplorer::new(profiles.clone(), connections.clone(), window, cx));
        let status_bar = cx.new(|cx| StatusBarView::new(profiles.clone(), cx));
        let sidebar_state = cx.new(|_| ResizableState::default());
        let copilot =
            cx.new(|cx| CopilotPanel::new(profiles.clone(), connections.clone(), window, cx));
        let copilot_state = cx.new(|_| ResizableState::default());

        // The welcome view lives outside the dock: the center shows it while the dock is empty,
        // and the first real tab replaces it without making "Welcome" a closable tab.
        let workspace = cx.weak_entity();
        let on_close: crate::dock_skin::CloseTab = Rc::new(
            move |panel_id: PanelId, window: &mut Window, cx: &mut App| {
                let _ = workspace.update(cx, |this, cx| this.close_tab(panel_id, window, cx));
            },
        );
        let dock_area =
            crate::dock_skin::dock_area("anvil-main-dock", Some(1), on_close, window, cx);

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _, event: &DockEvent, window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.on_dock_layout_changed(window, cx);
                    this.mark_session_dirty(cx);
                }
            },
        ));

        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            let next = SavedWindow::from_window_bounds(window.window_bounds());
            if this.window_bounds != Some(next) {
                this.window_bounds = Some(next);
                this.mark_session_dirty(cx);
            }
        }));

        // Use `subscribe_in`: the callback runs while this view is already borrowed, so it must
        // receive the window directly instead of re-entering through an entity update.
        subscriptions.push(cx.subscribe_in(
            &explorer,
            window,
            |this, _, event: &ExplorerEvent, window, cx| {
                this.on_explorer_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &copilot,
            window,
            |this, _, event: &CopilotEvent, window, cx| {
                this.on_copilot_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &profiles,
            window,
            |this, _, event: &ProfilesEvent, window, cx| {
                if matches!(event, ProfilesEvent::Changed) {
                    this.sync_connection_panels(window, cx);
                    this.try_restore_session(window, cx);
                    this.try_open_demo(window, cx);
                }
            },
        ));

        // A demo log panel can only be created once its connection is ready; the request waits
        // for the matching `StateChanged` event instead of polling.
        subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| {
                if matches!(event, ConnectionEvent::StateChanged(_)) {
                    this.try_open_demo(window, cx);
                }
            },
        ));

        // Closing the app must not leave provider sockets open. The manager owns every session,
        // so one call starts all the disconnects; quitting then waits for them (bounded by a short
        // timeout) so the Terminate frames leave before the I/O runtime is shut down.
        subscriptions.push(cx.on_app_quit(|this, cx| {
            this.flush_session(cx);
            let disconnects = this
                .connections
                .update(cx, |manager, cx| manager.disconnect_all(cx));
            let deadline = cx.background_executor().timer(DISCONNECT_TIMEOUT);
            async move {
                wait_until(
                    async move {
                        for disconnect in disconnects {
                            let _ = disconnect.await;
                        }
                    },
                    deadline,
                )
                .await;
            }
        }));

        subscriptions.push(cx.on_release(|this, cx| this.flush_session(cx)));

        if let Some(store) = session_store.clone() {
            let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<LoadOutcome> {
                Ok(store.load())
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.session_phase != SessionPhase::Waiting {
                        return;
                    }
                    let outcome = match result {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "could not load the saved workspace session"
                            );
                            LoadOutcome::Unreadable
                        }
                    };
                    this.loaded_session = Some(outcome);
                    this.try_restore_session(window, cx);
                });
            })
            .detach();
        }

        let known_profiles = profiles
            .read(cx)
            .profiles
            .iter()
            .map(|profile| (profile.id, profile.clone()))
            .collect();
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        Self {
            profiles,
            connections,
            explorer,
            status_bar,
            dock_area,
            consoles: ConsoleRegistry::new(),
            connection_panels: HashMap::new(),
            mongo_panels: HashMap::new(),
            log_panels: HashMap::new(),
            resource_panels: HashMap::new(),
            diagram_panels: HashMap::new(),
            known_profiles,
            sidebar_collapsed: false,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            sidebar_state,
            sidebar_anim_seq: 0,
            sidebar_animating_expand: false,
            sidebar_animating_collapse: false,
            copilot,
            copilot_open: false,
            copilot_width: COPILOT_DEFAULT_WIDTH,
            copilot_state,
            copilot_anim_seq: 0,
            copilot_animating: None,
            sql_result_orientation: ResultSplitOrientation::default(),
            session_store,
            session_phase,
            loaded_session: None,
            window_bounds,
            session_save_seq,
            last_saved_session,
            session_save_task: None,
            demo_request: None,
            demo_log_request: None,
            demo_sql_connection: None,
            focus_handle,
            _subscriptions: subscriptions,
        }
    }

    /// Whether the explorer is currently collapsed.
    pub fn sidebar_collapsed(&self) -> bool {
        self.sidebar_collapsed
    }

    /// Whether the Copilot island is open.
    pub fn copilot_open(&self) -> bool {
        self.copilot_open
    }

    /// The Copilot panel entity owned by the workspace.
    pub fn copilot(&self) -> Entity<CopilotPanel> {
        self.copilot.clone()
    }

    /// Collects every center tab in visual order and the active panel of the focused or first
    /// populated tab group.
    fn center_tabs(&self, window: Option<&Window>, cx: &App) -> (Vec<PanelId>, Option<PanelId>) {
        let area = self.dock_area.read(cx);
        let Some(tree) = area.layout(DockPlacement::Center) else {
            return (Vec::new(), None);
        };
        let zoomed = area.zoomed_group();
        let mut panels_in_order = Vec::new();
        let mut focused_active = None;
        let mut zoomed_active = None;
        let mut first_active = None;
        tree.root().walk(&mut |node| {
            let PaneRef::Tabs { panels, active_ix } = node.kind() else {
                return;
            };
            panels_in_order.extend_from_slice(panels);
            let active = panels.get(active_ix).copied();
            if first_active.is_none() && !panels.is_empty() {
                first_active = active;
            }
            if zoomed == Some(node.id()) {
                zoomed_active = active;
            }
            if focused_active.is_none()
                && let Some(window) = window
                && panels.iter().any(|panel_id| {
                    area.panel(*panel_id)
                        .is_some_and(|view| view.focus_handle(cx).contains_focused(window, cx))
                })
            {
                focused_active = active;
            }
        });
        (
            panels_in_order,
            focused_active.or(zoomed_active).or(first_active),
        )
    }

    /// Persisted description of the current center tabs and sidebar layout.
    fn snapshot_session(&self, cx: &App) -> WorkspaceSession {
        let (panel_ids, active_panel_id) = self.center_tabs(None, cx);
        let mut tabs = Vec::new();
        let mut active_tab = None;

        for panel_id in panel_ids {
            let saved = if let Some(entry) = self
                .consoles
                .iter()
                .find(|entry| entry.value.panel_id == panel_id)
            {
                Some(entry.value.panel.read(cx).saved_tab(cx))
            } else if let Some(tab) = self
                .connection_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
            {
                match &tab.panel {
                    OpenPanel::Generic(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::Kv(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::Queue(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::Bucket(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::CiCd(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::Mongo(panel) => Some(panel.read(cx).saved_tab(cx)),
                    OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => None,
                }
            } else if let Some(tab) = self
                .mongo_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
            {
                match &tab.panel {
                    OpenPanel::Mongo(panel) => Some(panel.read(cx).saved_tab(cx)),
                    _ => None,
                }
            } else {
                // Log, resource and diagram viewers are not persisted in v1.
                None
            };

            if let Some(saved) = saved {
                if Some(panel_id) == active_panel_id {
                    active_tab = Some(tabs.len());
                }
                tabs.push(saved);
            }
        }

        WorkspaceSession {
            version: SESSION_VERSION,
            tabs,
            active_tab,
            sidebar: SavedSidebar {
                collapsed: self.sidebar_collapsed,
                width: Some(f32::from(self.sidebar_width)),
            },
            copilot: SavedCopilot {
                open: self.copilot_open,
                width: f32::from(self.copilot_width),
            },
            sql_result_orientation: self.sql_result_orientation,
            window: self.window_bounds,
        }
    }

    fn last_saved_is(&self, snapshot: &WorkspaceSession) -> bool {
        self.last_saved_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|(_, last)| last == snapshot)
    }

    fn record_saved_session(
        last_saved: &Mutex<Option<(u64, WorkspaceSession)>>,
        seq: u64,
        snapshot: WorkspaceSession,
    ) {
        let mut saved = last_saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if saved
            .as_ref()
            .is_none_or(|(saved_seq, _)| seq >= *saved_seq)
        {
            *saved = Some((seq, snapshot));
        }
    }

    fn apply_sidebar_width(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let width = clamp_sidebar_width(width);
        self.sidebar_width = width;
        if !self.sidebar_state.read(cx).sizes().is_empty() {
            self.sidebar_state.update(cx, |state, cx| {
                state.resize_panel(0, width, window, cx);
            });
        }
    }

    fn apply_copilot_width(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let width = clamp_copilot_width(width);
        self.copilot_width = width;
        if !self.copilot_state.read(cx).sizes().is_empty() {
            self.copilot_state.update(cx, |state, cx| {
                state.resize_panel(1, width, window, cx);
            });
        }
    }

    /// Restores the saved workspace once both the profile list and the session file have loaded.
    fn try_restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_phase != SessionPhase::Waiting
            || self.loaded_session.is_none()
            || !self.profiles.read(cx).loaded
        {
            return;
        }
        let Some(outcome) = self.loaded_session.clone() else {
            return;
        };

        let session = match outcome {
            LoadOutcome::Unsupported | LoadOutcome::Unreadable => {
                self.session_phase = SessionPhase::Disabled;
                return;
            }
            LoadOutcome::Missing | LoadOutcome::Corrupt => {
                self.session_phase = SessionPhase::Active;
                return;
            }
            LoadOutcome::Loaded(session) => session,
        };

        self.sidebar_collapsed = session.sidebar.collapsed;
        if let Some(width) = session.sidebar.width {
            self.apply_sidebar_width(px(width), window, cx);
        }
        self.copilot_open = session.copilot.open;
        self.apply_copilot_width(px(session.copilot.width), window, cx);
        self.sql_result_orientation = session.sql_result_orientation;
        let existing_panels: Vec<_> = self
            .consoles
            .iter()
            .map(|entry| entry.value.panel.clone())
            .collect();
        for panel in existing_panels {
            panel.update(cx, |panel, cx| {
                panel.set_result_orientation(self.sql_result_orientation, cx);
            });
        }

        let profiles = self.profiles.read(cx).profiles.clone();
        let providers = AppServices::global(cx).providers.clone();
        let (planned_tabs, planned_active) = restore_plan(&session, &profiles, providers.as_ref());

        let (user_panel_ids, user_active_panel_id) = self.center_tabs(Some(window), cx);
        let user_views: Vec<(PanelId, Arc<dyn BasePanelView>)> = user_panel_ids
            .iter()
            .filter_map(|panel_id| {
                self.dock_area
                    .read(cx)
                    .panel(*panel_id)
                    .cloned()
                    .map(|view| (*panel_id, view))
            })
            .collect();
        let user_active_index = user_active_panel_id.and_then(|active| {
            user_views
                .iter()
                .position(|(panel_id, _)| *panel_id == active)
        });

        let mut restored_views: Vec<(PanelId, Arc<dyn BasePanelView>)> = Vec::new();
        let mut saved_to_layout = vec![None; planned_tabs.len()];
        for (ix, tab) in planned_tabs.into_iter().enumerate() {
            let connection_id = tab.connection_id();
            let Some(profile) = profiles
                .iter()
                .find(|profile| profile.id == connection_id)
                .cloned()
            else {
                continue;
            };

            if let SavedTab::Document {
                database,
                collection,
                ..
            } = &tab
            {
                if self.mongo_panels.contains_key(&mongo_key(
                    connection_id,
                    database.as_deref(),
                    collection.as_deref(),
                )) {
                    // A user MongoDB tab opened before restore finished already owns this key.
                    continue;
                }
            } else if !matches!(tab, SavedTab::Sql { .. })
                && self.connection_panels.contains_key(&connection_id)
            {
                // A user tab opened before restore finished already owns this connection.
                continue;
            }

            let window = &mut *window;
            match tab {
                SavedTab::Sql {
                    ordinal,
                    database,
                    text,
                    table_source,
                    ..
                } => {
                    let table_console = table_source.is_some();
                    let ordinal = if self.consoles.iter_connection(connection_id).any(|entry| {
                        entry.ordinal == ordinal
                            && entry.value.panel.read(cx).table_source().is_some() == table_console
                    }) {
                        self.next_console_ordinal(connection_id, table_console, cx)
                    } else {
                        ordinal
                    };
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        SqlPanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            ordinal,
                            database,
                            text,
                            table_source,
                            window,
                            cx,
                        )
                    });
                    let panel_id = PanelId::from(panel.entity_id());
                    let view = self.build_console(panel, connection_id, ordinal, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::Kv { db_index, .. } => {
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        KvPanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            db_index,
                            window,
                            cx,
                        )
                    });
                    let open = OpenPanel::Kv(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::Queue {
                    vhost, exchanges, ..
                } => {
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        QueuePanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            vhost,
                            exchanges,
                            window,
                            cx,
                        )
                    });
                    let open = OpenPanel::Queue(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::Bucket { bucket, prefix, .. } => {
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        BucketPanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            bucket,
                            prefix,
                            window,
                            cx,
                        )
                    });
                    let open = OpenPanel::Bucket(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::CiCd { folder, job, .. } => {
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        CiCdPanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            folder,
                            job,
                            window,
                            cx,
                        )
                    });
                    let open = OpenPanel::CiCd(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::Document {
                    database,
                    collection,
                    mode,
                    filter,
                    sort,
                    projection,
                    pipeline,
                    ..
                } => {
                    let panel_profile = profile.clone();
                    let panel_profiles = self.profiles.clone();
                    let panel_connections = self.connections.clone();
                    let panel = cx.new(|cx| {
                        MongoPanel::restored(
                            panel_profile,
                            panel_profiles,
                            panel_connections,
                            database,
                            collection,
                            mode,
                            filter,
                            sort,
                            projection,
                            pipeline,
                            window,
                            cx,
                        )
                    });
                    let open = OpenPanel::Mongo(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
                SavedTab::Summary { .. } => {
                    let panel = cx.new(|cx| ConnectionPanel::new(profile.clone(), cx));
                    let open = OpenPanel::Generic(panel);
                    let panel_id = PanelId::from(open.entity_id());
                    let view = self.build_domain_tab(connection_id, open, window, cx);
                    saved_to_layout[ix] = Some(restored_views.len());
                    restored_views.push((panel_id, view));
                }
            }
        }

        let restored_active = planned_active.and_then(|active| {
            saved_to_layout
                .get(active)
                .copied()
                .flatten()
                .or_else(|| {
                    (0..active)
                        .rev()
                        .find_map(|left| saved_to_layout.get(left).copied().flatten())
                })
                .or_else(|| saved_to_layout.iter().copied().flatten().next())
        });

        let restored_count = restored_views.len();
        let user_count = user_views.len();
        let total = restored_count + user_count;
        let active_ix = if user_count > 0 {
            restored_count + user_active_index.unwrap_or(0)
        } else {
            restored_active.unwrap_or(0)
        };
        let active_ix = active_ix.min(total.saturating_sub(1));
        let active_panel_id = if user_count > 0 {
            user_active_index
                .and_then(|ix| user_views.get(ix).map(|(panel_id, _)| *panel_id))
                .or_else(|| user_views.first().map(|(panel_id, _)| *panel_id))
        } else {
            restored_views.get(active_ix).map(|(panel_id, _)| *panel_id)
        };

        if total > 0 {
            let mut layout = DockLayout::tabs();
            for (_, view) in restored_views.into_iter().chain(user_views) {
                layout = layout.panel_view(view, cx);
            }
            let layout = layout.active_index(active_ix);
            self.dock_area
                .update(cx, |area, cx| area.set_center(layout, window, cx));

            if let Some(panel_id) = active_panel_id {
                let key = self
                    .consoles
                    .iter()
                    .find(|entry| entry.value.panel_id == panel_id)
                    .map(|entry| entry.key);
                if let Some(key) = key {
                    self.consoles.touch(key);
                }
            }
        }

        let snapshot = self.snapshot_session(cx);
        *self
            .last_saved_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((0, snapshot));
        self.session_phase = SessionPhase::Active;
        cx.notify();
    }

    /// Schedules a debounced background save of the workspace session.
    ///
    /// Returning early while a timer is already pending makes continuous edits flush at a steady
    /// cadence instead of postponing the save until the user stops typing.
    fn mark_session_dirty(&mut self, cx: &mut Context<Self>) {
        if self.session_phase != SessionPhase::Active {
            return;
        }
        if self.session_save_task.is_some() {
            return;
        }

        let timer = cx.background_executor().timer(SESSION_SAVE_DEBOUNCE);
        self.session_save_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                this.session_save_task = None;
                if this.session_phase != SessionPhase::Active {
                    return;
                }
                let Some(store) = this.session_store.clone() else {
                    return;
                };
                let snapshot = this.snapshot_session(cx);
                if this.last_saved_is(&snapshot) {
                    return;
                }
                let seq = this.session_save_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let last_saved = this.last_saved_session.clone();
                runtime::spawn_blocking_io(cx, move || {
                    let result = store.save(seq, &snapshot);
                    match result {
                        Ok(()) => {
                            Self::record_saved_session(&last_saved, seq, snapshot);
                            Ok(())
                        }
                        Err(err) => {
                            tracing::warn!("could not save workspace session: {err}");
                            Err(err)
                        }
                    }
                })
                .detach();
            });
        }));
    }

    /// Writes the current workspace session synchronously during quit or window release.
    fn flush_session(&self, cx: &App) {
        if self.session_phase != SessionPhase::Active {
            return;
        }
        let Some(store) = &self.session_store else {
            return;
        };
        let snapshot = self.snapshot_session(cx);
        if self.last_saved_is(&snapshot) {
            return;
        }
        let seq = self.session_save_seq.fetch_add(1, Ordering::Relaxed) + 1;
        match store.save(seq, &snapshot) {
            Ok(()) => {
                Self::record_saved_session(&self.last_saved_session, seq, snapshot);
            }
            Err(err) => {
                tracing::warn!("could not save workspace session: {err}");
            }
        }
    }

    /// Shows the welcome view while the center dock holds no visible panel, otherwise the dock.
    fn render_center(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.render_welcome(cx)
        } else {
            self.dock_area.clone().into_any_element()
        }
    }

    /// First-run center view: product hero, starting actions and keyboard shortcuts.
    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let m = crate::mod_key();
        let shortcut_items: [(&str, String); 7] = [
            ("New connection", format!("{m}+N")),
            ("New query console", format!("{m}+Shift+Q")),
            ("Run query", format!("{m}+Enter")),
            ("Cancel query", "Esc".to_string()),
            ("Expand snippet", "Tab".to_string()),
            ("Completions", format!("{m}+Space")),
            ("Toggle theme", format!("{m}+Shift+T")),
        ];
        const BRAND_STRIP: [ServiceKind; 5] = [
            ServiceKind::Postgres,
            ServiceKind::MongoDb,
            ServiceKind::Redis,
            ServiceKind::RabbitMq,
            ServiceKind::S3,
        ];

        let theme = cx.theme().clone();

        let brand_strip = h_flex()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .children(
                BRAND_STRIP
                    .into_iter()
                    .map(|kind| service_brand_icon(kind, px(16.))),
            );

        let hero = v_flex()
            .items_center()
            .gap_2()
            .child(img(brand::LOGO_PATH).size(px(40.)).flex_shrink_0())
            .child(div().text_2xl().font_semibold().child("Anvil"))
            .child(
                div()
                    .text_sm()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child("Native workspace for databases, queues, web endpoints, and CI/CD."),
            )
            .child(brand_strip);

        let get_started = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_5()
            .rounded(px(10.))
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .debug_selector(|| "welcome-get-started".to_string())
            .child(div().text_sm().font_semibold().child("Get started"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Open a saved connection from the sidebar, or add a new one."),
            )
            .child(
                Button::new("welcome-new-connection")
                    .debug_selector(|| "welcome-new-connection".to_string())
                    .primary()
                    .icon(IconName::Plus)
                    .label("New Connection")
                    .w_full()
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(NewConnection), cx);
                    }),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("welcome-import-datagrip")
                            .debug_selector(|| "welcome-import-datagrip".to_string())
                            .small()
                            .outline()
                            .label("Import from DataGrip")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_datagrip_import_dialog(window, cx);
                            })),
                    )
                    .child(
                        Button::new("welcome-import-dbeaver")
                            .debug_selector(|| "welcome-import-dbeaver".to_string())
                            .small()
                            .outline()
                            .label("Import from DBeaver")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_dbeaver_import_dialog(window, cx);
                            })),
                    ),
            );

        let mut shortcuts = v_flex().w_full().min_w_0().gap_2();
        for (label, keys) in &shortcut_items {
            shortcuts = shortcuts.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(*label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(5.))
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.foreground)
                            .child(keys.clone()),
                    ),
            );
        }

        let keyboard = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_5()
            .rounded(px(10.))
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .debug_selector(|| "welcome-shortcuts".to_string())
            .child(div().text_sm().font_semibold().child("Keyboard Shortcuts"))
            .child(shortcuts);

        let content = v_flex().w_full().max_w(px(680.)).gap_6().child(hero).child(
            h_flex()
                .w_full()
                .items_start()
                .gap_4()
                .child(get_started)
                .child(keyboard),
        );

        v_flex()
            .id("welcome-panel")
            .debug_selector(|| "welcome-panel".to_string())
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p_8()
            .child(fade_slide_in("welcome-hero", content))
            .into_any_element()
    }

    /// Renders the center column: a single full-height island, or for an active SQL console an
    /// editor island and a separate result island (below by default, or to the right when
    /// [`ResultSplitOrientation::Right`] is active) with a canvas gutter between them.
    fn render_center_column(&self, cx: &mut Context<Self>) -> AnyElement {
        let active_panel_id = self.center_tabs(None, cx).1;
        let Some(console) = active_panel_id.and_then(|panel_id| {
            self.consoles
                .iter()
                .find(|entry| entry.value.panel_id == panel_id)
        }) else {
            return islands::island("center-island", islands::RADIUS, self.render_center(cx), cx)
                .into_any_element();
        };
        let center_view = self.render_center(cx);
        let result_view = console.value.result_view.clone();
        match self.sql_result_orientation {
            ResultSplitOrientation::Bottom => {
                let split_state = console.value.panel.read(cx).split_state();
                v_resizable("workspace-sql-result-split")
                    .with_state(&split_state)
                    .with_handle_appearance(islands::gutter_handle())
                    .child(
                        resizable_panel().size_range(px(40.)..Pixels::MAX).child(
                            div()
                                .size_full()
                                .pb(islands::HALF_GAP)
                                .child(islands::island(
                                    "center-island",
                                    islands::RADIUS,
                                    center_view,
                                    cx,
                                )),
                        ),
                    )
                    .child(
                        resizable_panel()
                            .size(px(220.))
                            .size_range(px(40.)..Pixels::MAX)
                            .child(
                                div()
                                    .size_full()
                                    .pt(islands::HALF_GAP)
                                    .child(islands::island(
                                        "sql-result-island",
                                        islands::RADIUS,
                                        result_view,
                                        cx,
                                    )),
                            ),
                    )
                    .into_any_element()
            }
            ResultSplitOrientation::Right => {
                let split_state = console.value.panel.read(cx).horizontal_split_state();
                h_resizable("workspace-sql-result-split-h")
                    .with_state(&split_state)
                    .with_handle_appearance(islands::gutter_handle())
                    .child(
                        resizable_panel().size_range(px(40.)..Pixels::MAX).child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "center-island",
                                    islands::RADIUS,
                                    center_view,
                                    cx,
                                )),
                        ),
                    )
                    .child(
                        resizable_panel()
                            .size(px(420.))
                            .size_range(px(160.)..Pixels::MAX)
                            .child(
                                div()
                                    .size_full()
                                    .pl(islands::HALF_GAP)
                                    .child(islands::island(
                                        "sql-result-island",
                                        islands::RADIUS,
                                        result_view,
                                        cx,
                                    )),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    /// Toggles the SQL result dock between the bottom and right of the console.
    fn toggle_sql_result_orientation(&mut self, cx: &mut Context<Self>) {
        let next = match self.sql_result_orientation {
            ResultSplitOrientation::Bottom => ResultSplitOrientation::Right,
            ResultSplitOrientation::Right => ResultSplitOrientation::Bottom,
        };
        self.set_sql_result_orientation(next, cx);
    }

    fn set_sql_result_orientation(
        &mut self,
        orientation: ResultSplitOrientation,
        cx: &mut Context<Self>,
    ) {
        if self.sql_result_orientation == orientation {
            return;
        }
        self.sql_result_orientation = orientation;
        let panels: Vec<_> = self
            .consoles
            .iter()
            .map(|entry| entry.value.panel.clone())
            .collect();
        for panel in panels {
            panel.update(cx, |panel, cx| {
                panel.set_result_orientation(orientation, cx)
            });
        }
        self.mark_session_dirty(cx);
        cx.notify();
    }

    /// Renders the center island and, when open, the right-side Copilot island beside it.
    fn render_center_and_copilot(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(anim) = self.copilot_animating {
            let (from, to) = match anim {
                CopilotAnim::Opening => (px(0.), self.copilot_width),
                CopilotAnim::Closing => (self.copilot_width, px(0.)),
            };
            return h_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .gap(islands::GAP)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_column(cx)),
                )
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(islands::island(
                            "copilot-island",
                            islands::RADIUS,
                            self.copilot.clone(),
                            cx,
                        ))
                        .with_animation(
                            ("copilot-width-anim", self.copilot_anim_seq),
                            Animation::new(COPILOT_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| el.w(from + (to - from) * t),
                        ),
                )
                .into_any_element();
        }

        if !self.copilot_open {
            return self.render_center_column(cx);
        }

        let workspace = cx.weak_entity();
        h_resizable("workspace-copilot-split")
            .with_state(&self.copilot_state)
            .with_handle_appearance(islands::gutter_handle())
            .on_resize(move |state, _window, cx| {
                let Some(width) = state.read(cx).sizes().last().copied() else {
                    return;
                };
                let width = clamp_copilot_width(width);
                let _ = workspace.update(cx, |this, cx| {
                    if this.copilot_width != width {
                        this.copilot_width = width;
                        this.mark_session_dirty(cx);
                    }
                });
            })
            .child(
                resizable_panel().child(
                    div()
                        .size_full()
                        .pr(islands::HALF_GAP)
                        .child(self.render_center_column(cx)),
                ),
            )
            .child(
                resizable_panel()
                    .size(self.copilot_width)
                    .size_range(COPILOT_MIN_WIDTH..COPILOT_MAX_WIDTH)
                    .child(
                        div()
                            .size_full()
                            .pl(islands::HALF_GAP)
                            .child(islands::island(
                                "copilot-island",
                                islands::RADIUS,
                                self.copilot.clone(),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// Keeps the open-panel registries in line with the dock after a layout change.
    ///
    /// Panels can leave the dock without going through [`Self::close_tab`] (a drag close or a
    /// dialog closing its tab, for example), so every layout pass prunes stale entries and hands
    /// focus back to the workspace whenever the center becomes empty.
    fn on_dock_layout_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        {
            let dock = self.dock_area.read(cx);
            self.log_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.resource_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.diagram_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.mongo_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());

            let stale_connections: Vec<Uuid> = self
                .connection_panels
                .iter()
                .filter(|(_, tab)| dock.panel(tab.panel_id()).is_none())
                .map(|(id, _)| *id)
                .collect();
            for id in stale_connections {
                self.connection_panels.remove(&id);
            }

            let stale_consoles: Vec<EntityId> = self
                .consoles
                .iter()
                .filter(|entry| dock.panel(entry.value.panel_id).is_none())
                .map(|entry| entry.key)
                .collect();
            for key in stale_consoles {
                self.consoles.remove(key);
            }
        };

        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.focus_handle.focus(window, cx);
        }
        self.sync_copilot_context(cx);
        cx.notify();
    }

    /// Requests that the named connection be opened and its sample query run once loaded.
    ///
    /// This powers the `ANVIL_DEMO=1` visual verification mode: the profile reload is
    /// asynchronous, so the request is retried from the profile-list subscription.
    pub fn open_demo_connection(
        &mut self,
        connection_name: impl Into<String>,
        sql: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: Some(sql.into()),
            mongo_collection: None,
        });
        self.try_open_demo(window, cx);
    }

    /// Requests that the named connection be opened in its domain panel.
    ///
    /// Used by the `ANVIL_DEMO_VIEW` visual verification mode for the Redis, RabbitMQ, MinIO
    /// and CI/CD panels, which do not run a SQL query.
    pub fn open_demo_panel(
        &mut self,
        connection_name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: None,
            mongo_collection: None,
        });
        self.try_open_demo(window, cx);
    }

    /// Requests that the named MongoDB collection be opened in its document panel.
    ///
    /// Used by `ANVIL_DEMO_VIEW=mongodb` so the demo lands directly on a collection browser.
    pub fn open_demo_mongo_collection(
        &mut self,
        connection_name: impl Into<String>,
        database: impl Into<String>,
        collection: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: None,
            mongo_collection: Some((database.into(), collection.into())),
        });
        self.try_open_demo(window, cx);
    }

    /// Requests the demo log panel without requiring the cluster to be connected yet.
    ///
    /// The request waits for the profile list and the live session; `open_demo_logs_with_focus`
    /// controls whether the log tab steals focus from the SQL console.
    pub fn open_demo_logs(
        &mut self,
        connection_name: impl Into<String>,
        namespace: impl Into<String>,
        pod_name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_demo_logs_with_focus(connection_name, namespace, pod_name, true, window, cx);
    }

    /// Like [`Self::open_demo_logs`], but keeps the SQL console focused when `focus` is false.
    pub fn open_demo_logs_with_focus(
        &mut self,
        connection_name: impl Into<String>,
        namespace: impl Into<String>,
        pod_name: impl Into<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_log_request = Some(DemoLogRequest {
            connection_name: connection_name.into(),
            namespace: namespace.into(),
            pod_name: pod_name.into(),
            focus,
        });
        self.try_open_demo(window, cx);
    }

    fn try_open_demo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut sql_connection = None;
        if let Some(request) = self.demo_request.clone()
            && let Some(id) = self
                .profiles
                .read(cx)
                .profiles
                .iter()
                .find(|profile| profile.name == request.connection_name)
                .map(|profile| profile.id)
        {
            self.demo_request = None;
            let sql = request.sql.clone();
            if sql.is_some() {
                // Expand env group → connection → database → public → Tables in the explorer and
                // select the first relation, connecting the session on the way.
                self.explorer
                    .update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
            }
            if let Some((database, collection)) = request.mongo_collection.clone() {
                self.open_mongo_collection(
                    id,
                    Some(database),
                    TableRef {
                        schema: None,
                        name: collection,
                        kind: "collection".to_string(),
                        row_estimate: None,
                    },
                    window,
                    cx,
                );
            } else {
                self.open_connection(id, window, cx);
            }

            if let Some(sql) = sql {
                self.with_sql_panel(id, cx, |panel, cx| {
                    panel.queue_demo_query(sql, window, cx);
                });
                sql_connection = Some(id);
                self.demo_sql_connection = Some(id);
            }
        }

        let focus_logs = self
            .demo_log_request
            .as_ref()
            .is_none_or(|request| request.focus);
        let opened_logs = self.try_open_demo_logs(window, cx);
        // Opening a tab activates it, so a demo that should land on the SQL console re-selects
        // that tab after the log panel exists. The log request is kept when the connection is not
        // ready yet and retried from the connection event; the last demo SQL connection is
        // remembered so that later retry still knows where to hand focus back.
        if opened_logs
            && !focus_logs
            && let Some(id) = sql_connection.or(self.demo_sql_connection)
        {
            self.select_connection_panel(id, window, cx);
        }
    }

    /// Opens the pending demo log panel once its connection is ready.
    fn try_open_demo_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(request) = self.demo_log_request.clone() else {
            return false;
        };
        let Some(id) = self
            .profiles
            .read(cx)
            .profiles
            .iter()
            .find(|profile| profile.name == request.connection_name)
            .map(|profile| profile.id)
        else {
            return false;
        };
        if self.connections.read(cx).logs(id).is_none() {
            self.connections
                .update(cx, |manager, cx| manager.ensure_connected(id, cx));
            return false;
        }

        self.demo_log_request = None;
        let target = LogTarget {
            kind: Some(ResourceKind::Pod),
            namespace: Some(request.namespace.clone()),
            name: request.pod_name.clone(),
            container: None,
        };
        let title = format!("{}/{}", request.namespace, request.pod_name);
        self.open_logs(id, target, title, request.focus, window, cx);
        true
    }

    /// Selects a dock tab, zooming out first when its group is hidden behind a zoomed one.
    fn select_dock_panel(&self, panel_id: PanelId, window: &mut Window, cx: &mut Context<Self>) {
        self.dock_area.update(cx, |area, cx| {
            let hidden = area
                .zoomed_group()
                .is_some_and(|zoomed| panel_group(area, panel_id) != Some(zoomed));
            if hidden {
                area.set_zoomed_out(window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });
    }

    /// Adds a panel to the center region, zooming out first when its group would be hidden.
    fn add_center_panel(
        &self,
        panel_view: Arc<dyn BasePanelView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dock_area.update(cx, |area, cx| {
            let hidden = area
                .zoomed_group()
                .is_some_and(|zoomed| center_merge_group(area) != Some(zoomed));
            if hidden {
                area.set_zoomed_out(window, cx);
            }
            area.add_panel_view(panel_view, DockPlacement::Center, None, window, cx);
        });
    }

    fn select_connection_panel(&self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel_id) = self
            .consoles
            .most_recent(id)
            .map(|entry| entry.value.panel_id)
        else {
            return;
        };
        self.select_dock_panel(panel_id, window, cx);
    }

    /// Opens or focuses the log panel of a resource target.
    fn open_logs(
        &mut self,
        connection_id: Uuid,
        target: LogTarget,
        title: String,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = log_key(connection_id, &target);
        if let Some(tab) = self.log_panels.get(&key) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                if focus {
                    self.select_dock_panel(panel_id, window, cx);
                }
                return;
            }
            self.log_panels.remove(&key);
        }

        let Some(provider) = self.connections.read(cx).logs(connection_id) else {
            return;
        };
        let profile = self.profiles.read(cx).profile(connection_id).cloned();
        let connection_color = profile.as_ref().and_then(|profile| profile.color);
        let profile_kind = profile.as_ref().map(|profile| profile.kind);
        let source = LogSource {
            connection_id,
            title: SharedString::from(title),
            provider,
            target,
            follow: true,
            tail_lines: Some(500),
        };
        let panel = cx.new(|cx| {
            LogPanel::new_with_profile_kind(source, connection_color, profile_kind, window, cx)
        });
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |_this: &mut Self,
             _panel,
             _event: &gpui_kit::component::dock::PanelEvent,
             _window,
             _cx| {},
        );
        let panel_view = panel_handle(panel.clone());
        self.log_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Log(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Opens or focuses the YAML / Describe viewer of a resource.
    fn open_resource(
        &mut self,
        connection_id: Uuid,
        reference: ResourceRef,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = resource_key(connection_id, &reference);
        if let Some(tab) = self.resource_panels.get(&key) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                if focus {
                    self.select_dock_panel(panel_id, window, cx);
                }
                return;
            }
            self.resource_panels.remove(&key);
        }

        let Some(provider) = self.connections.read(cx).resources(connection_id) else {
            return;
        };
        let connection_color = self
            .profiles
            .read(cx)
            .profile(connection_id)
            .and_then(|profile| profile.color);
        let panel = cx
            .new(|cx| ResourcePanel::new(connection_id, provider, reference, connection_color, cx));
        let panel_view = panel_handle(panel.clone());
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _, event: &ResourcePanelEvent, window, cx| match event {
                ResourcePanelEvent::OpenCopilot { focus, prompt } => {
                    this.open_copilot_for_focus(focus.clone(), Some(prompt.clone()), window, cx);
                }
            },
        );
        self.resource_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Resource(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Opens or focuses the ER diagram tab identified by connection, database and scope.
    fn open_diagram(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        scope: DiagramScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_registered_sql_provider(connection_id, cx) {
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let key = diagram_key(connection_id, database.as_deref(), &scope);
        if let Some(tab) = self.diagram_panels.get(&key) {
            let panel_id = tab.panel_id();
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            self.diagram_panels.remove(&key);
        }

        let connections = self.connections.clone();
        let db_for_connect = database.clone();
        let id = profile.id;
        self.connections
            .update(cx, |manager, cx| match db_for_connect {
                Some(database) => manager.ensure_database_connected(id, database, cx),
                None => manager.ensure_connected(id, cx),
            });

        let panel =
            cx.new(|cx| DiagramPanel::new(profile, connections, database, scope, window, cx));
        let panel_view = panel_handle(panel.clone());
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, panel, event: &DiagramPanelEvent, _window, cx| match event {
                DiagramPanelEvent::Closed(_) => {
                    this.diagram_panels
                        .retain(|_, tab| tab.panel.entity_id() != panel.entity_id());
                    cx.notify();
                }
                DiagramPanelEvent::TitleChanged => {
                    this.dock_area.update(cx, |_, cx| cx.notify());
                }
            },
        );
        self.diagram_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Diagram(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Whether `connection_id` names a SQL connection whose provider is registered.
    fn has_registered_sql_provider(&self, connection_id: Uuid, cx: &App) -> bool {
        let Some(profile) = self.profiles.read(cx).profile(connection_id) else {
            return false;
        };
        let providers = AppServices::global(cx).providers.clone();
        panel_flavor(profile, providers.as_ref()) == PanelFlavor::Sql
    }

    /// Whether `connection_id` names a MongoDB connection whose provider is registered.
    fn has_registered_document_provider(&self, connection_id: Uuid, cx: &App) -> bool {
        let Some(profile) = self.profiles.read(cx).profile(connection_id) else {
            return false;
        };
        let providers = AppServices::global(cx).providers.clone();
        panel_flavor(profile, providers.as_ref()) == PanelFlavor::Document
    }

    /// Opens a dedicated MongoDB collection tab, or focuses the existing one.
    fn open_mongo_collection(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        table: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let database = database.or_else(|| profile.database.clone());
        let key = mongo_key(connection_id, database.as_deref(), Some(&table.name));
        if let Some(tab) = self.mongo_panels.get(&key) {
            let panel_id = tab.panel_id();
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            self.mongo_panels.remove(&key);
        }
        let Some(database) = database else {
            return;
        };
        let collection_type = collection_type_from_kind(&table.kind);
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let panel = cx.new(|cx| {
            MongoPanel::for_collection(
                profile,
                profiles,
                connections,
                database,
                table.name.clone(),
                collection_type,
                window,
                cx,
            )
        });
        let open = OpenPanel::Mongo(panel);
        let panel_view = self.build_domain_tab(connection_id, open, window, cx);
        self.add_center_panel(panel_view, window, cx);
    }

    fn on_explorer_event(
        &mut self,
        event: ExplorerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExplorerEvent::Selected(id) => {
                // Selection alone never forces a tab open; only its title bar follows it.
                self.profiles
                    .update(cx, |model, cx| model.select(Some(id), cx));
            }
            ExplorerEvent::OpenConsole {
                connection_id,
                database,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    let switch_database = database.is_some();
                    let _ = self.reuse_or_open_console(
                        connection_id,
                        database,
                        switch_database,
                        window,
                        cx,
                    );
                } else {
                    self.open_connection(connection_id, window, cx);
                    if let Some(database) = database {
                        self.with_sql_panel(connection_id, cx, |panel, cx| {
                            panel.set_active_database(Some(database), cx);
                        });
                    }
                }
            }
            ExplorerEvent::NewConsole {
                connection_id,
                database,
            } => {
                self.new_console(connection_id, database, window, cx);
            }
            ExplorerEvent::NewDataSource(kind) => {
                // Close the dropdown menu before opening the dialog so its focus restoration
                // cannot steal focus back from the new dialog.
                cx.defer_in(window, move |this, window, cx| {
                    this.open_new_connection_dialog(kind, window, cx);
                });
            }
            ExplorerEvent::ImportFromDbeaver => {
                cx.defer_in(window, move |this, window, cx| {
                    this.open_dbeaver_import_dialog(window, cx);
                });
            }
            ExplorerEvent::ImportFromDataGrip => {
                cx.defer_in(window, move |this, window, cx| {
                    this.open_datagrip_import_dialog(window, cx);
                });
            }
            ExplorerEvent::OpenTable {
                connection_id,
                database,
                table,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    self.open_table_console(connection_id, database, table, window, cx);
                } else if self.has_registered_document_provider(connection_id, cx) {
                    self.open_mongo_collection(connection_id, database, table, window, cx);
                } else {
                    self.open_connection(connection_id, window, cx);
                }
            }
            ExplorerEvent::ShowDiagram {
                connection_id,
                database,
                scope,
            } => {
                self.open_diagram(connection_id, database, scope, window, cx);
            }
            ExplorerEvent::InsertText {
                connection_id,
                text,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    if let Some(panel) =
                        self.reuse_or_open_console(connection_id, None, false, window, cx)
                    {
                        panel.update(cx, |panel, cx| {
                            panel.insert_text(&text, window, cx);
                        });
                    }
                } else {
                    self.open_connection(connection_id, window, cx);
                }
            }
            ExplorerEvent::ShowRoutineDefinition {
                connection_id,
                database,
                routine,
            } => {
                let provider = {
                    let manager = self.connections.read(cx);
                    manager.sql_for_database(connection_id, database.as_deref())
                };
                let Some(provider) = provider else {
                    if let Some(panel) = self.open_new_console(connection_id, database, window, cx)
                    {
                        panel.update(cx, |panel, cx| {
                            panel.set_editor_text(
                                "-- Failed to load routine definition:\n\
                                 -- No active connection for this database.",
                                window,
                                cx,
                            );
                        });
                    }
                    return;
                };
                let task = runtime::spawn_io(cx, async move {
                    provider.get_routine_definition(&routine).await
                });
                cx.spawn_in(window, async move |this, cx| {
                    let result = task.await;
                    let text = match result {
                        Ok(sql) => sql,
                        Err(err) => routine_definition_error_comment(&err.to_string()),
                    };
                    let _ = this.update_in(cx, |this, window, cx| {
                        let Some(panel) =
                            this.open_new_console(connection_id, database, window, cx)
                        else {
                            return;
                        };
                        panel.update(cx, |panel, cx| panel.set_editor_text(text, window, cx));
                    });
                })
                .detach();
            }
            ExplorerEvent::Edit(id) => {
                let profile = self.profiles.read(cx).profile(id).cloned();
                if let Some(profile) = profile {
                    self.open_edit_connection_dialog(profile, window, cx);
                }
            }
            ExplorerEvent::ConfigureDatabases(id) => {
                if self.profiles.read(cx).profile(id).is_some() {
                    dialogs::open_database_picker_dialog(
                        id,
                        self.profiles.clone(),
                        self.connections.clone(),
                        window,
                        cx,
                    );
                }
            }
            ExplorerEvent::Delete(id) => {
                let profile = self.profiles.read(cx).profile(id).cloned();
                if let Some(profile) = profile {
                    self.confirm_delete(profile, window, cx);
                }
            }
            ExplorerEvent::OpenLogs {
                connection_id,
                target,
                title,
            } => {
                self.open_logs(connection_id, target, title, true, window, cx);
            }
            ExplorerEvent::InspectResource {
                connection_id,
                reference,
            } => {
                self.on_inspect_resource(connection_id, reference, window, cx);
            }

            ExplorerEvent::OpenRole {
                connection_id,
                role,
            } => {
                cx.defer_in(window, move |this, window, cx| {
                    dialogs::open_role_dialog(
                        connection_id,
                        role.clone(),
                        this.profiles.clone(),
                        this.connections.clone(),
                        window,
                        cx,
                    );
                });
            }
            ExplorerEvent::InspectPrincipal {
                connection_id,
                database,
                kind,
                principal,
            } => {
                cx.defer_in(window, move |this, window, cx| {
                    dialogs::open_principal_dialog(
                        connection_id,
                        database.clone(),
                        kind,
                        principal.clone(),
                        this.connections.clone(),
                        window,
                        cx,
                    );
                });
            }
        }
    }

    /// Opens or focuses the panel that owns the inspected resource.
    ///
    /// Unknown kinds keep the generic resource viewer; Redis databases, RabbitMQ
    /// virtual hosts, S3 buckets and CI/CD jobs focus the matching domain panel instead.
    fn on_inspect_resource(
        &mut self,
        connection_id: Uuid,
        reference: ResourceRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let providers = AppServices::global(cx).providers.clone();
        let flavor = panel_flavor(&profile, providers.as_ref());

        match route_resource(flavor, &reference) {
            ResourceRoute::KvDatabase(index) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Kv(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_database(index, window, cx));
                }
            }
            ResourceRoute::QueueVHost(vhost) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Queue(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_vhost(vhost, window, cx));
                }
            }
            ResourceRoute::Bucket(bucket) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Bucket(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_bucket(bucket, window, cx));
                }
            }
            ResourceRoute::CiCdJob(job) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::CiCd(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_job(job, window, cx));
                }
            }
            ResourceRoute::Resource => {
                self.open_resource(connection_id, reference, true, window, cx);
            }
        }
    }

    fn open_new_connection_dialog(
        &mut self,
        kind: ServiceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        dialogs::open_new_connection_dialog(kind, self.profiles.clone(), window, cx);
    }

    fn open_edit_connection_dialog(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        dialogs::open_edit_connection_dialog(profile, self.profiles.clone(), window, cx);
    }

    fn open_service_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dbeaver_workspace = cx.entity();
        let datagrip_workspace = cx.entity();
        dialogs::open_service_picker_dialog_with_imports(
            self.profiles.clone(),
            Some(Rc::new(move |window, cx| {
                let workspace = dbeaver_workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.open_dbeaver_import_dialog(window, cx);
                });
            })),
            Some(Rc::new(move |window, cx| {
                let workspace = datagrip_workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.open_datagrip_import_dialog(window, cx);
                });
            })),
            window,
            cx,
        );
    }

    /// Opens the DBeaver import dialog for the current Anvil profiles.
    pub fn open_dbeaver_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing_profiles = self.profiles.read(cx).profiles.clone();
        let workspace = cx.entity();
        dialogs::open_dbeaver_import_dialog(
            existing_profiles,
            move |entries, _window, cx| {
                let workspace = workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.import_connections(entries, cx);
                });
            },
            window,
            cx,
        );
    }

    /// Opens the DataGrip import dialog for the current Anvil profiles.
    pub fn open_datagrip_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing_profiles = self.profiles.read(cx).profiles.clone();
        let workspace = cx.entity();
        dialogs::open_datagrip_import_dialog(
            existing_profiles,
            move |entries, _window, cx| {
                let workspace = workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.import_connections_from(entries, "DataGrip", cx);
                });
            },
            window,
            cx,
        );
    }

    /// Persists imported profiles and their non-empty secrets, then refreshes the profile list.
    ///
    /// Secrets go through the profile service's secret store keyed by profile id; plaintext
    /// passwords are never written into the profile document. Each entry is validated and saved
    /// independently so one invalid connection cannot roll back or hide the others.
    pub fn import_connections(
        &mut self,
        entries: Vec<(ConnectionProfile, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        self.import_connections_from(entries, "DBeaver", cx);
    }

    /// Persists imported profiles and reports `source_label` in the status message.
    pub fn import_connections_from(
        &mut self,
        entries: Vec<(ConnectionProfile, Option<String>)>,
        source_label: &'static str,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let services = AppServices::global(cx);
        let service = services.profile_service();
        let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<(usize, Vec<String>)> {
            let mut imported_count = 0usize;
            let mut failures = Vec::new();
            for (profile, secret) in entries {
                let label = profile.name.clone();
                match service.save(profile, secret.filter(|secret| !secret.is_empty())) {
                    Ok(()) => imported_count += 1,
                    Err(error) => failures.push(format!("{label}: {error}")),
                }
            }
            Ok((imported_count, failures))
        });

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let (imported_count, failures) = match result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        this.profiles.update(cx, |model, cx| {
                            model.set_status(
                                StatusMessage::error(format!(
                                    "{source_label} import failed: {error}"
                                )),
                                cx,
                            );
                        });
                        cx.notify();
                        return;
                    }
                };
                if imported_count > 0 {
                    let message = if failures.is_empty() {
                        format!("Imported {imported_count} connections from {source_label}")
                    } else {
                        format!(
                            "Imported {imported_count} from {source_label} ({} failed: {})",
                            failures.len(),
                            failures.join("; ")
                        )
                    };
                    this.profiles.update(cx, |model, cx| {
                        model.set_status(
                            if failures.is_empty() {
                                StatusMessage::success(message)
                            } else {
                                StatusMessage::error(message)
                            },
                            cx,
                        );
                        model.reload(cx);
                    });
                    cx.notify();
                } else if !failures.is_empty() {
                    let message = format!(
                        "{source_label} import failed ({} failed: {})",
                        failures.len(),
                        failures.join("; ")
                    );
                    this.profiles.update(cx, |model, cx| {
                        model.set_status(StatusMessage::error(message), cx);
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_ai_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        dialogs::open_ai_settings_dialog(window, cx);
    }

    /// Registers a SQL console and wires its events for both live opening and session restore.
    fn build_console(
        &mut self,
        panel: Entity<SqlPanel>,
        connection_id: Uuid,
        ordinal: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Arc<dyn BasePanelView> {
        let console_key = panel.entity_id();
        let panel_id = PanelId::from(console_key);
        let subscription = cx.subscribe_in(
            &panel,
            window,
            move |this, _panel, event: &SqlPanelEvent, window, cx| match event {
                SqlPanelEvent::Closed(_) => {
                    if this.consoles.remove(console_key).is_some() {
                        cx.notify();
                    }
                }
                SqlPanelEvent::Activated => this.consoles.touch(console_key),
                SqlPanelEvent::TitleChanged => {
                    this.dock_area.update(cx, |_, cx| cx.notify());
                }
                SqlPanelEvent::SessionChanged => {
                    this.mark_session_dirty(cx);
                    if this.center_tabs(None, cx).1 == Some(panel_id) {
                        this.sync_copilot_context(cx);
                    }
                }
                SqlPanelEvent::OpenCopilot { focus, prompt } => {
                    this.open_copilot_for_focus(focus.clone(), prompt.clone(), window, cx);
                }
                SqlPanelEvent::ToggleResultOrientation => {
                    this.toggle_sql_result_orientation(cx);
                }
            },
        );

        panel.update(cx, |panel, cx| panel.set_console_ordinal(ordinal, cx));
        let orientation = self.sql_result_orientation;
        panel.update(cx, |panel, cx| {
            panel.set_external_result_pane(true);
            panel.set_result_orientation(orientation, cx);
        });
        let result_view = cx.new(|cx| SqlResultIslandView::new(panel.clone(), cx));
        let panel_view = panel_handle(panel.clone());
        self.consoles.insert(
            console_key,
            connection_id,
            ordinal,
            ConsoleTab {
                panel,
                panel_id,
                result_view,
                _subscription: subscription,
            },
        );
        panel_view
    }

    /// Registers a domain or summary panel and wires its events for live opening and restore.
    fn build_domain_tab(
        &mut self,
        connection_id: Uuid,
        open: OpenPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Arc<dyn BasePanelView> {
        let subscription = match &open {
            OpenPanel::Generic(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &ConnectionPanelEvent, window, cx| {
                    let ConnectionPanelEvent::Closed(id) = event;
                    this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                },
            ),
            OpenPanel::Kv(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &KvPanelEvent, window, cx| match event {
                    KvPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    KvPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Queue(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &QueuePanelEvent, window, cx| match event {
                    QueuePanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    QueuePanelEvent::OpenCopilot { focus, prompt } => {
                        this.open_copilot_for_focus(
                            focus.clone(),
                            Some(prompt.clone()),
                            window,
                            cx,
                        );
                    }
                    QueuePanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Bucket(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &BucketPanelEvent, window, cx| match event {
                    BucketPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    BucketPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::CiCd(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &CiCdPanelEvent, window, cx| match event {
                    CiCdPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    CiCdPanelEvent::OpenCopilot { focus, prompt } => {
                        this.open_copilot_for_focus(
                            focus.clone(),
                            Some(prompt.clone()),
                            window,
                            cx,
                        );
                    }
                    CiCdPanelEvent::OpenLogs {
                        connection_id,
                        target,
                        title,
                    } => {
                        this.open_logs(
                            *connection_id,
                            target.clone(),
                            title.clone(),
                            true,
                            window,
                            cx,
                        );
                    }
                    CiCdPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Mongo(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &MongoPanelEvent, _window, cx| match event {
                    MongoPanelEvent::Closed(_) => {
                        this.mongo_panels
                            .retain(|_, tab| tab.panel.entity_id() != panel.entity_id());
                        cx.notify();
                    }
                    MongoPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => {
                unreachable!("auxiliary viewers are not domain connection tabs")
            }
        };

        let tab = OpenTab {
            panel: open,
            _subscription: Some(subscription),
        };
        let key = match &tab.panel {
            OpenPanel::Mongo(panel) => Some(mongo_key(
                connection_id,
                panel.read(cx).database(),
                panel.read(cx).collection(),
            )),
            _ => None,
        };
        let panel_view = tab.panel.panel_view();
        if let Some(key) = key {
            self.mongo_panels.insert(key, tab);
        } else {
            self.connection_panels.insert(connection_id, tab);
        }
        panel_view
    }

    fn open_connection(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.read(cx).profile(id).cloned() else {
            return;
        };

        self.profiles
            .update(cx, |model, cx| model.select(Some(id), cx));

        if profile.kind == ServiceKind::MongoDb {
            let mut candidates: Vec<(String, PanelId, bool)> = self
                .mongo_panels
                .iter()
                .filter_map(|(key, tab)| match &tab.panel {
                    OpenPanel::Mongo(panel) if panel.read(cx).profile().id == id => Some((
                        key.clone(),
                        tab.panel_id(),
                        panel.read(cx).collection().is_none(),
                    )),
                    _ => None,
                })
                .collect();
            candidates
                .sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));
            if let Some((_, panel_id, _)) = candidates.into_iter().next() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            let profiles = self.profiles.clone();
            let connections = self.connections.clone();
            let panel = cx.new(|cx| MongoPanel::new(profile, profiles, connections, window, cx));
            let open = OpenPanel::Mongo(panel);
            let panel_view = self.build_domain_tab(id, open, window, cx);
            self.add_center_panel(panel_view, window, cx);
            return;
        }

        if let Some(tab) = self.connection_panels.get(&id) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            self.select_dock_panel(panel_id, window, cx);
            return;
        }

        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let providers = AppServices::global(cx).providers.clone();

        let open = match panel_flavor(&profile, providers.as_ref()) {
            PanelFlavor::Sql => {
                let _ = self.reuse_or_open_console(id, None, false, window, cx);
                return;
            }
            PanelFlavor::Kv => {
                let panel = cx.new(|cx| KvPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Kv(panel)
            }
            PanelFlavor::Queue => {
                let panel =
                    cx.new(|cx| QueuePanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Queue(panel)
            }
            PanelFlavor::Bucket => {
                let panel =
                    cx.new(|cx| BucketPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Bucket(panel)
            }
            PanelFlavor::CiCd => {
                let panel = cx.new(|cx| CiCdPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::CiCd(panel)
            }
            PanelFlavor::Document => {
                let panel =
                    cx.new(|cx| MongoPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Mongo(panel)
            }
            PanelFlavor::Generic => {
                let panel = cx.new(|cx| ConnectionPanel::new(profile, cx));
                OpenPanel::Generic(panel)
            }
        };

        let panel_view = self.build_domain_tab(id, open, window, cx);
        self.add_center_panel(panel_view, window, cx);
    }

    /// Opens a brand-new SQL console on `connection_id`, optionally starting on `database`.
    fn new_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.open_new_console(connection_id, database, window, cx);
    }

    /// Lowest unused positive ordinal for consoles of `connection_id` in one numbering pool.
    ///
    /// Manual consoles and table preview tabs are numbered independently so table tabs never
    /// consume `console_1`, `console_2`, … from manually created consoles.
    fn next_console_ordinal(&self, connection_id: Uuid, table_console: bool, cx: &App) -> u32 {
        self.consoles.next_ordinal_where(connection_id, |entry| {
            entry.value.panel.read(cx).table_source().is_some() == table_console
        })
    }

    fn open_new_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqlPanel>> {
        if !self.has_registered_sql_provider(connection_id, cx) {
            return None;
        }
        let profile = self.profiles.read(cx).profile(connection_id).cloned()?;
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let ordinal = self.next_console_ordinal(connection_id, false, cx);
        let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
        let panel_view = self.build_console(panel.clone(), connection_id, ordinal, window, cx);
        if let Some(database) = database {
            panel.update(cx, |panel, cx| {
                panel.set_active_database(Some(database), cx)
            });
        }
        self.add_center_panel(panel_view, window, cx);

        let panel_for_focus = panel.clone();
        cx.defer_in(window, move |_this, window, cx| {
            panel_for_focus.update(cx, |panel, cx| panel.focus_editor(window, cx));
        });
        Some(panel)
    }

    /// Opens a dedicated SQL console tab for `table`, or focuses its existing tab.
    ///
    /// DataGrip/DBeaver style: each table preview gets its own tab titled with the table name,
    /// and double-clicking the same table again focuses that tab instead of duplicating it or
    /// overwriting another console's query.
    fn open_table_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        table: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = OpenedTableSource {
            connection_id,
            database: database.clone(),
            schema: table.schema.clone(),
            name: table.name.clone(),
        };
        let existing = self
            .consoles
            .iter_connection(connection_id)
            .find(|entry| entry.value.panel.read(cx).table_source() == Some(&source))
            .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id));
        if let Some((key, panel, panel_id)) = existing {
            self.consoles.touch(key);
            self.select_dock_panel(panel_id, window, cx);
            cx.defer_in(window, move |_this, window, cx| {
                panel.update(cx, |panel, cx| panel.focus_editor(window, cx));
            });
            return;
        }

        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let ordinal = self.next_console_ordinal(connection_id, true, cx);
        let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
        panel.update(cx, |panel, cx| {
            panel.set_table_source(Some(source), cx);
        });
        let panel_view = self.build_console(panel.clone(), connection_id, ordinal, window, cx);
        self.add_center_panel(panel_view, window, cx);
        panel.update(cx, |panel, cx| {
            panel.preview_table(&table, database, window, cx);
        });

        let panel_for_focus = panel.clone();
        cx.defer_in(window, move |_this, window, cx| {
            panel_for_focus.update(cx, |panel, cx| panel.focus_editor(window, cx));
        });
    }

    /// Focuses the most recent SQL console of `connection_id`, or opens `console_1` when none
    /// is open.
    fn reuse_or_open_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        switch_database: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqlPanel>> {
        if let Some((key, panel, panel_id)) = self
            .consoles
            .most_recent(connection_id)
            .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id))
        {
            self.consoles.touch(key);
            self.select_dock_panel(panel_id, window, cx);
            if switch_database {
                let differs = panel.read(cx).active_database().map(str::to_string) != database;
                if differs {
                    panel.update(cx, |panel, cx| panel.set_active_database(database, cx));
                    self.dock_area.update(cx, |_, cx| cx.notify());
                }
            }
            cx.defer_in(window, move |_this, window, cx| {
                panel.update(cx, |panel, cx| panel.focus_editor(window, cx));
            });
            return self
                .consoles
                .most_recent(connection_id)
                .map(|entry| entry.value.panel.clone());
        }

        self.new_console(connection_id, database, window, cx);
        self.consoles
            .most_recent(connection_id)
            .map(|entry| entry.value.panel.clone())
    }

    /// Runs `update` against the most recently used SQL console of `id` when one is open.
    fn with_sql_panel(
        &mut self,
        id: Uuid,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut SqlPanel, &mut Context<SqlPanel>),
    ) {
        let Some(panel) = self
            .consoles
            .most_recent(id)
            .map(|entry| entry.value.panel.clone())
        else {
            return;
        };
        panel.update(cx, update);
    }

    /// Drops a closed panel from the map, unless a newer panel reused the connection id.
    fn forget_closed_panel(
        &mut self,
        id: Uuid,
        entity_id: EntityId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .connection_panels
            .get(&id)
            .is_some_and(|tab| tab.panel.entity_id() == entity_id);
        if matches {
            // Dropping the tab also drops its subscription, so the panel is left unobserved.
            self.connection_panels.remove(&id);
        }
        cx.notify();
    }

    /// Closes the tab of `id` and removes it from the dock.
    fn close_panel(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.connection_panels.remove(&id) else {
            return;
        };
        // The tab is already unlinked from the map, so a `Closed` event raised while the panel
        // is removed finds no entry; the subscription drops together with the tab.
        match tab.panel {
            OpenPanel::Generic(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Kv(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Queue(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Bucket(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::CiCd(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Log(panel) => {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Resource(panel) => {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Diagram(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Mongo(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
    }

    /// Closes every SQL console of `id`, marking each panel as pointing at a missing profile.
    fn close_consoles(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let removed = self.consoles.remove_connection(id);
        for entry in removed {
            let panel = entry.value.panel;
            panel.update(cx, |panel, cx| panel.mark_missing(cx));
            self.dock_area
                .update(cx, |area, cx| area.remove_panel(panel, window, cx));
        }
    }

    /// Closes one dock tab and forgets its owner in the matching registry.
    ///
    /// Removing the registry entry before the dock panel means the panel's removal callback
    /// cannot release a lease or drop an entry twice. Closing a console only drops its lease;
    /// the shared [`ConnectionManager`] session stays open for the explorer and other consoles.
    fn close_active_tab_action(
        &mut self,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel_id) = self.center_tabs(None, cx).1 else {
            return;
        };
        if force {
            self.close_tab(panel_id, window, cx);
            return;
        }
        let entity = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let entity = entity.clone();
            dialog
                .title("Close tab?")
                .child(
                    div()
                        .text_sm()
                        .child("Close this tab? Unsaved changes may be lost."),
                )
                .footer(
                    gpui_kit::component::dialog::DialogFooter::new()
                        .child(
                            gpui_kit::component::dialog::DialogClose::new()
                                .trigger(|button| button.label("Cancel")),
                        )
                        .child(
                            Button::new("confirm-close-tab")
                                .danger()
                                .label("Close Tab")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = entity.update(cx, |this, cx| {
                                        this.close_tab(panel_id, window, cx)
                                    });
                                }),
                        ),
                )
        });
    }

    fn close_tab(&mut self, panel_id: PanelId, window: &mut Window, cx: &mut Context<Self>) {
        let console_key = self
            .consoles
            .iter()
            .find(|entry| PanelId::from(entry.key) == panel_id)
            .map(|entry| entry.key);
        let connection_id = self
            .connection_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(id, _)| *id);
        let log_key = self
            .log_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let resource_key = self
            .resource_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let diagram_key = self
            .diagram_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let mongo_key_value = self
            .mongo_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());

        if let Some(key) = console_key {
            if let Some(entry) = self.consoles.remove(key) {
                let panel = entry.value.panel;
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(id) = connection_id {
            if let Some(tab) = self.connection_panels.remove(&id) {
                match tab.panel {
                    OpenPanel::Generic(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Kv(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Queue(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Bucket(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::CiCd(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Log(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Resource(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Diagram(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Mongo(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                }
            }
        } else if let Some(key) = mongo_key_value {
            if let Some(tab) = self.mongo_panels.remove(&key)
                && let OpenPanel::Mongo(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = log_key {
            if let Some(tab) = self.log_panels.remove(&key)
                && let OpenPanel::Log(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = resource_key {
            if let Some(tab) = self.resource_panels.remove(&key)
                && let OpenPanel::Resource(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = diagram_key {
            if let Some(tab) = self.diagram_panels.remove(&key)
                && let OpenPanel::Diagram(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else {
            return;
        }

        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Closes the log, resource and diagram tabs of a deleted profile.
    fn close_connection_extras(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let log_keys: Vec<String> = self
            .log_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Log(panel) if panel.read(cx).connection_id() == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in log_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Log(panel),
                ..
            }) = self.log_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let resource_keys: Vec<String> = self
            .resource_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Resource(panel) if panel.read(cx).connection_id() == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in resource_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Resource(panel),
                ..
            }) = self.resource_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let mongo_keys: Vec<String> = self
            .mongo_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Mongo(panel) if panel.read(cx).profile().id == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in mongo_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Mongo(panel),
                ..
            }) = self.mongo_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let mut diagram_keys: Vec<String> = self
            .diagram_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Diagram(panel) if panel.read(cx).profile().id == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        diagram_keys.sort();
        for key in diagram_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Diagram(panel),
                ..
            }) = self.diagram_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
    }

    fn sync_connection_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profiles = self.profiles.read(cx).profiles.clone();
        let providers = AppServices::global(cx).providers.clone();
        let current: HashMap<Uuid, ConnectionProfile> = profiles
            .iter()
            .map(|profile| (profile.id, profile.clone()))
            .collect();

        // Deleted profiles: drop the session and every tab it owned. The explorer also observes
        // the profile list, so its rows and expanded state disappear on their own.
        let removed: Vec<Uuid> = self
            .known_profiles
            .keys()
            .filter(|id| !current.contains_key(*id))
            .copied()
            .collect();
        for id in removed {
            self.connections
                .update(cx, |manager, cx| manager.remove_profile(id, cx));
            self.close_consoles(id, window, cx);
            self.close_panel(id, window, cx);
            self.close_connection_extras(id, window, cx);
        }

        // Edited profiles: reconnect active sessions with the new endpoint.
        for (id, profile) in &current {
            if self
                .known_profiles
                .get(id)
                .is_some_and(|known| connection_parameters_changed(known, profile))
            {
                self.connections.update(cx, |manager, cx| {
                    manager.invalidate_profile(*id, true, cx);
                });
            }
        }

        let mut updates = Vec::new();
        let mut close = Vec::new();

        for (id, tab) in &self.connection_panels {
            match current.get(id) {
                Some(profile) => {
                    let opens_expected = tab
                        .panel
                        .flavor()
                        .is_some_and(|flavor| flavor == panel_flavor(profile, providers.as_ref()));
                    if !opens_expected {
                        // The service kind moved between panels (or lost its provider); the old
                        // tab cannot represent the edited profile any more.
                        close.push(*id);
                    } else {
                        updates.push((*id, profile.clone()));
                    }
                }
                None => close.push(*id),
            }
        }

        for (id, profile) in updates {
            let Some(tab) = self.connection_panels.get(&id) else {
                continue;
            };
            match &tab.panel {
                OpenPanel::Generic(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Kv(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Queue(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Bucket(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::CiCd(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Mongo(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => {}
            }
        }

        for id in close {
            self.close_panel(id, window, cx);
        }

        // MongoDB collection tabs are tracked in `mongo_panels`; keep every open collection on
        // a valid Document connection and drop tabs whose connection vanished or changed kind.
        let mut mongo_updates: Vec<(Entity<MongoPanel>, ConnectionProfile)> = Vec::new();
        let mut mongo_close: Vec<String> = Vec::new();
        for (key, tab) in &self.mongo_panels {
            let OpenPanel::Mongo(panel) = &tab.panel else {
                continue;
            };
            let id = panel.read(cx).profile().id;
            match current.get(&id) {
                Some(profile)
                    if panel_flavor(profile, providers.as_ref()) == PanelFlavor::Document =>
                {
                    mongo_updates.push((panel.clone(), profile.clone()));
                }
                _ => mongo_close.push(key.clone()),
            }
        }
        mongo_close.sort();
        for key in mongo_close {
            if let Some(OpenTab {
                panel: OpenPanel::Mongo(panel),
                ..
            }) = self.mongo_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
        for (panel, profile) in mongo_updates {
            panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
        }

        // Diagram tabs stay open across color/name edits, but drop when their profile vanishes
        // or no longer belongs to a SQL provider.
        let mut diagram_updates: Vec<(Entity<DiagramPanel>, ConnectionProfile, bool)> = Vec::new();
        let mut diagram_close: Vec<String> = Vec::new();
        for (key, tab) in &self.diagram_panels {
            let OpenPanel::Diagram(panel) = &tab.panel else {
                continue;
            };
            let id = panel.read(cx).profile().id;
            match current.get(&id) {
                Some(profile) if panel_flavor(profile, providers.as_ref()) == PanelFlavor::Sql => {
                    let params_changed = self
                        .known_profiles
                        .get(&id)
                        .is_some_and(|known| connection_parameters_changed(known, profile));
                    diagram_updates.push((panel.clone(), profile.clone(), params_changed));
                }
                _ => diagram_close.push(key.clone()),
            }
        }
        diagram_close.sort();
        for key in diagram_close {
            if let Some(OpenTab {
                panel: OpenPanel::Diagram(panel),
                ..
            }) = self.diagram_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
        for (panel, profile, params_changed) in diagram_updates {
            panel.update(cx, |panel, cx| {
                panel.set_profile(profile, cx);
                if params_changed {
                    panel.refresh(cx);
                }
            });
        }

        // SQL consoles are tracked outside `connection_panels`; sync every console of each
        // connection and drop those whose profile vanished or no longer opens a SQL panel.
        let mut console_connections: HashMap<Uuid, Vec<Entity<SqlPanel>>> = HashMap::new();
        for entry in self.consoles.iter() {
            console_connections
                .entry(entry.connection_id)
                .or_default()
                .push(entry.value.panel.clone());
        }
        for (id, panels) in console_connections {
            let Some(profile) = current.get(&id) else {
                self.close_consoles(id, window, cx);
                continue;
            };
            if panel_flavor(profile, providers.as_ref()) != PanelFlavor::Sql {
                self.close_consoles(id, window, cx);
                continue;
            }

            let params_changed = self
                .known_profiles
                .get(&id)
                .is_some_and(|known| connection_parameters_changed(known, profile));
            for panel in panels {
                let needs_connect = panel.read(cx).needs_connect();
                panel.update(cx, |panel, cx| {
                    panel.set_profile(profile.clone(), cx);
                    if params_changed && !needs_connect {
                        let database = panel.active_database().map(str::to_string);
                        panel.set_active_database(database, cx);
                    }
                });
            }
            if params_changed {
                self.dock_area.update(cx, |_, cx| cx.notify());
            }
        }

        // Panels stay open across color/name edits when the profile identity is unchanged

        // Log and resource viewers only need the color tag and service kind, not the full profile.
        for tab in self.log_panels.values() {
            if let OpenPanel::Log(panel) = &tab.panel {
                let id = panel.read(cx).connection_id();
                let profile = current.get(&id);
                let color = profile.and_then(|profile| profile.color);
                let kind = profile.map(|profile| profile.kind);
                panel.update(cx, |panel, cx| {
                    panel.set_connection_color(color, cx);
                    panel.set_profile_kind(kind, cx);
                });
            }
        }
        for tab in self.resource_panels.values() {
            if let OpenPanel::Resource(panel) = &tab.panel {
                let color = current
                    .get(&panel.read(cx).connection_id())
                    .and_then(|profile| profile.color);
                panel.update(cx, |panel, cx| panel.set_connection_color(color, cx));
            }
        }

        // Panel entities repaint themselves, but the dock's tab bar reads their titles from the
        // area, so it needs a nudge to redraw renamed or removed connections.
        self.dock_area.update(cx, |_, cx| cx.notify());
        self.known_profiles = current;
        if self.copilot_open {
            self.sync_copilot_context(cx);
        }
    }

    fn confirm_delete(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = profile.id;
        let name = profile.name.clone();
        let environment = profile.environment;
        let profiles = self.profiles.clone();

        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let profiles = profiles.clone();
            alert
                .confirm()
                .title("Delete connection")
                .description(format!(
                    "Delete \"{name}\" ({})? Its stored secret is removed as well.",
                    env_style::display_name(environment)
                ))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _window, cx| {
                    profiles.update(cx, |model, cx| model.delete(id, cx).detach());
                    true
                })
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        self.sidebar_anim_seq = self.sidebar_anim_seq.wrapping_add(1);
        let seq = self.sidebar_anim_seq;
        if self.sidebar_collapsed {
            self.sidebar_animating_expand = false;
            self.sidebar_animating_collapse = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(SIDEBAR_TOGGLE_ANIMATION)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.sidebar_anim_seq == seq && this.sidebar_animating_collapse {
                        this.sidebar_animating_collapse = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.sidebar_animating_collapse = false;
            self.sidebar_animating_expand = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(SIDEBAR_TOGGLE_ANIMATION)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.sidebar_anim_seq == seq && this.sidebar_animating_expand {
                        this.sidebar_animating_expand = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.mark_session_dirty(cx);
        cx.notify();
    }

    /// Opens or closes the right-side Copilot island.
    pub fn toggle_copilot(&mut self, cx: &mut Context<Self>) {
        let open = !self.copilot_open;
        self.animate_copilot(open, cx);
    }

    /// Applies the new logical Copilot state and runs the 200ms width animation toward it.
    fn animate_copilot(&mut self, open: bool, cx: &mut Context<Self>) {
        self.start_copilot_transition(open, cx);
        if open {
            self.sync_copilot_context(cx);
        }
    }

    /// Starts the Copilot open/close transition without changing its context.
    fn start_copilot_transition(&mut self, open: bool, cx: &mut Context<Self>) {
        self.copilot_open = open;
        self.copilot_anim_seq = self.copilot_anim_seq.wrapping_add(1);
        let seq = self.copilot_anim_seq;
        self.copilot_animating = Some(if open {
            CopilotAnim::Opening
        } else {
            CopilotAnim::Closing
        });
        self.mark_session_dirty(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(COPILOT_TOGGLE_ANIMATION)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copilot_anim_seq == seq {
                    this.copilot_animating = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn close_copilot(&mut self, cx: &mut Context<Self>) {
        if !self.copilot_open {
            return;
        }
        self.animate_copilot(false, cx);
    }

    /// Reads the active center tab's environment, connection, database and focus for Copilot.
    fn active_copilot_context(
        &self,
        cx: &App,
    ) -> (
        Option<Environment>,
        Option<Uuid>,
        Option<String>,
        Option<AgentFocus>,
    ) {
        let active_panel = self.center_tabs(None, cx).1;
        if let Some(panel_id) = active_panel {
            let console = self
                .consoles
                .iter()
                .find(|entry| entry.value.panel_id == panel_id)
                .map(|entry| entry.value.panel.clone());
            if let Some(panel) = console {
                let panel = panel.read(cx);
                let profile = panel.profile();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.active_database().map(str::to_string),
                    Some(panel.agent_focus(cx)),
                );
            }

            let domain_tab = self
                .connection_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id);
            if let Some(tab) = domain_tab {
                match &tab.panel {
                    OpenPanel::Generic(panel) => {
                        let profile = panel.read(cx).profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(AgentFocus::General),
                        );
                    }
                    OpenPanel::Kv(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Queue(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Bucket(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::CiCd(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Mongo(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            panel.database().map(str::to_string),
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => {}
                }
            }

            let mongo_tab = self
                .mongo_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id);
            if let Some(tab) = mongo_tab
                && let OpenPanel::Mongo(panel) = &tab.panel
            {
                let panel = panel.read(cx);
                let profile = panel.profile().clone();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.database().map(str::to_string),
                    Some(panel.agent_focus()),
                );
            }

            let diagram = self
                .diagram_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Diagram(panel) => Some(panel.clone()),
                    _ => None,
                });
            if let Some(panel) = diagram {
                let panel = panel.read(cx);
                let profile = panel.profile();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.database().map(str::to_string),
                    Some(AgentFocus::General),
                );
            }

            let log_connection = self
                .log_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Log(panel) => Some(panel.read(cx).connection_id()),
                    _ => None,
                });
            if let Some(id) = log_connection {
                let profile = self.profiles.read(cx).profile(id).cloned();
                return (
                    profile.as_ref().map(|profile| profile.environment),
                    Some(id),
                    None,
                    Some(AgentFocus::General),
                );
            }

            let resource_panel = self
                .resource_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Resource(panel) => Some(panel.clone()),
                    _ => None,
                });
            if let Some(panel) = resource_panel {
                let panel = panel.read(cx);
                let id = panel.connection_id();
                let profile = self.profiles.read(cx).profile(id).cloned();
                return (
                    profile.as_ref().map(|profile| profile.environment),
                    Some(id),
                    None,
                    Some(panel.agent_focus()),
                );
            }
        }

        if let Some(id) = self.profiles.read(cx).selected {
            let profile = self.profiles.read(cx).profile(id).cloned();
            return (
                profile.as_ref().map(|profile| profile.environment),
                Some(id),
                None,
                Some(AgentFocus::General),
            );
        }
        (None, None, None, None)
    }

    fn sync_copilot_context(&mut self, cx: &mut Context<Self>) {
        let (environment, connection, database, focus) = self.active_copilot_context(cx);
        self.copilot.update(cx, |copilot, cx| {
            copilot.set_context(environment, connection, database, focus, cx);
        });
    }

    fn open_copilot_for_focus(
        &mut self,
        focus: AgentFocus,
        prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if prompt.is_some() && self.copilot.read(cx).is_running() {
            self.copilot.update(cx, |panel, cx| panel.notify_busy(cx));
            cx.notify();
            return;
        }
        if !self.copilot_open {
            self.start_copilot_transition(true, cx);
        }
        let (environment, connection, database) = match &focus {
            AgentFocus::General => {
                let (environment, connection, database, _) = self.active_copilot_context(cx);
                (environment, connection, database)
            }
            AgentFocus::Sql {
                connection,
                database,
                ..
            } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), database.clone())
            }
            AgentFocus::Document {
                connection,
                database,
                ..
            } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), database.clone())
            }
            AgentFocus::Queue { connection, .. }
            | AgentFocus::Resource { connection, .. }
            | AgentFocus::Key { connection, .. }
            | AgentFocus::Object { connection, .. }
            | AgentFocus::Build { connection, .. } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), None)
            }
        };
        let focus_for_panel = focus.clone();
        self.copilot.update(cx, |copilot, cx| {
            copilot.set_context(
                environment,
                connection,
                database,
                Some(focus_for_panel.clone()),
                cx,
            );
            if let Some(prompt) = prompt {
                copilot.launch_with_prompt(prompt, Some(focus_for_panel), window, cx);
            } else {
                cx.notify();
            }
        });
        self.mark_session_dirty(cx);
        cx.notify();
    }

    fn on_copilot_event(
        &mut self,
        event: CopilotEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CopilotEvent::CloseRequested => self.close_copilot(cx),
            CopilotEvent::OpenAiSettings => self.open_ai_settings_dialog(window, cx),
            CopilotEvent::InsertSql {
                connection,
                database,
                sql,
            } => {
                let switch_database = database.is_some();
                if let Some(panel) =
                    self.reuse_or_open_console(connection, database, switch_database, window, cx)
                {
                    panel.update(cx, |panel, cx| panel.insert_text(&sql, window, cx));
                }
            }
            CopilotEvent::RunSql {
                connection,
                database,
                sql,
            } => {
                let switch_database = database.is_some();
                let existing_has_sql = self
                    .consoles
                    .most_recent(connection)
                    .is_some_and(|entry| !entry.value.panel.read(cx).editor_is_empty(cx));
                let panel = if existing_has_sql {
                    // Never overwrite SQL the user already has in their console; open a fresh one.
                    self.open_new_console(connection, database, window, cx)
                } else {
                    self.reuse_or_open_console(connection, database, switch_database, window, cx)
                };
                if let Some(panel) = panel {
                    panel.update(cx, |panel, cx| panel.run_proposed_sql(sql, window, cx));
                }
            }
        }
    }

    /// Opens a new SQL console on whichever connection the current focus or selection targets.
    fn new_query_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let explorer_handle = self.explorer.read(cx).focus_handle(cx);
        let explorer_focused =
            explorer_handle.is_focused(window) || explorer_handle.contains_focused(window, cx);
        let explorer_target = self.explorer.read(cx).console_target(cx);

        let focused_console = if explorer_focused {
            None
        } else {
            self.consoles.iter().find_map(|entry| {
                let panel = entry.value.panel.read(cx);
                panel
                    .focus_handle(cx)
                    .contains_focused(window, cx)
                    .then(|| {
                        (
                            entry.connection_id,
                            panel.active_database().map(str::to_string),
                        )
                    })
            })
        };

        let target = if explorer_focused {
            explorer_target
        } else if focused_console.is_some() {
            focused_console
        } else if explorer_target.is_some() {
            explorer_target
        } else {
            self.consoles.most_recent_any().map(|entry| {
                let panel = entry.value.panel.read(cx);
                (
                    entry.connection_id,
                    panel.active_database().map(str::to_string),
                )
            })
        };

        if let Some((connection_id, database)) = target {
            self.new_console(connection_id, database, window, cx);
        } else {
            self.profiles.update(cx, |model, cx| {
                model.set_status(
                    StatusMessage::success("Select a PostgreSQL or MSSQL connection"),
                    cx,
                );
            });
        }
    }

    fn report_theme_status(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles
            .update(cx, |model, cx| model.set_status(message, cx));
        cx.notify();
    }

    fn import_theme_from_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("Import Theme (.json)")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.report_theme_status(
                            StatusMessage::error(format!(
                                "Could not open the file picker: {error}"
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let Ok(import_task) = this.update_in(cx, |_, _, cx| {
                let path = path.clone();
                runtime::spawn_blocking_io(cx, move || theme::import_theme_from_path(&path))
            }) else {
                return;
            };
            let result = import_task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(entry) => {
                    let applied = theme::apply_theme(&entry.id, Some(window), cx);
                    let message = if applied {
                        StatusMessage::success(format!("Imported theme \"{}\"", entry.name))
                    } else {
                        StatusMessage::error(format!(
                            "Imported theme \"{}\" but could not apply it",
                            entry.name
                        ))
                    };
                    this.report_theme_status(message, cx);
                }
                Err(error) => {
                    this.report_theme_status(
                        StatusMessage::error(format!("Theme import failed: {error}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn export_active_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let json = match theme::export_active_theme_json(cx) {
            Ok(json) => json,
            Err(error) => {
                self.report_theme_status(
                    StatusMessage::error(format!("Theme export failed: {error}")),
                    cx,
                );
                return;
            }
        };
        let suggested_name = format!("{}.json", theme::active_theme_id(cx));
        let directory = default_theme_export_dir();
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested_name));
        cx.spawn_in(window, async move |this, cx| {
            let path = match receiver.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.report_theme_status(
                            StatusMessage::error(format!(
                                "Could not open the file picker: {error}"
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            let display_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let Ok(write) = this.update_in(cx, |_, _, cx| {
                let path = path.clone();
                runtime::spawn_blocking_io(cx, move || -> CoreResult<()> {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, json.as_bytes())?;
                    Ok(())
                })
            }) else {
                return;
            };
            let outcome = write.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let message = match outcome {
                    Ok(()) => StatusMessage::success(format!("Exported theme to {display_name}")),
                    Err(error) => StatusMessage::error(format!("Theme export failed: {error}")),
                };
                this.report_theme_status(message, cx);
            });
        })
        .detach();
    }

    fn open_themes_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = runtime::spawn_blocking_io(cx, theme::open_themes_folder);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let message = match outcome {
                    Ok(path) => {
                        StatusMessage::success(format!("Opened themes folder: {}", path.display()))
                    }
                    Err(error) => {
                        StatusMessage::error(format!("Could not open themes folder: {error}"))
                    }
                };
                this.report_theme_status(message, cx);
            });
        })
        .detach();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active_theme_id = theme::active_theme_id(cx);
        let all_themes = theme::list_themes();
        let builtin_themes: Vec<_> = all_themes
            .iter()
            .filter(|entry| !entry.is_custom)
            .cloned()
            .collect();
        let custom_themes: Vec<_> = all_themes
            .iter()
            .filter(|entry| entry.is_custom)
            .cloned()
            .collect();
        let workspace = cx.entity().downgrade();
        TitleBar::new()
            .bg(theme.title_bar)
            .border_color(theme.title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .items_center()
                    .gap_1()
                    // The button is an interactive island inside TitleBar's Drag area, so
                    // Windows WM_NCHITTEST treats it as HTCLIENT instead of HTCAPTION.
                    .child(
                        h_flex().occlude().child(
                            Button::new("titlebar-toggle-sidebar")
                                .ghost()
                                .xsmall()
                                .icon(IconName::PanelLeft)
                                .accessibility_label("Toggle sidebar")
                                .tooltip("Toggle sidebar (Ctrl+B)")
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                        ),
                    )
                    .child(img(brand::LOGO_PATH).size(px(16.)).flex_shrink_0())
                    .child(div().text_sm().font_semibold().child("Anvil")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pr_2()
                    .items_center()
                    // Block hit-testing against TitleBar's underlying Drag area so
                    // Windows WM_NCHITTEST treats these buttons as HTCLIENT, not HTCAPTION.
                    .occlude()
                    .child(
                        Button::new("titlebar-copilot-toggle")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Sparkles))
                            .selected(self.copilot_open)
                            .accessibility_label("Toggle AI Copilot")
                            .tooltip("Toggle AI Copilot (Ctrl+Shift+I)")
                            .debug_selector(|| "titlebar-copilot-toggle".to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_copilot(cx))),
                    )
                    .child(
                        Button::new("titlebar-docs")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Info))
                            .accessibility_label("Docs")
                            .tooltip("Docs & guides")
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                menu.min_w(px(260.))
                                    .item(PopupMenuItem::new("Repository").on_click(|_, _, _| {
                                        open_external_url("https://github.com/tonyappsystem/kestrel");
                                    }))
                                    .item(PopupMenuItem::new("README / Guide").on_click(|_, _, _| {
                                        open_external_url("https://github.com/tonyappsystem/kestrel#readme");
                                    }))
                                    .separator()
                                    .item(PopupMenuItem::new("Firebird Docs").on_click(|_, _, _| {
                                        open_external_url("https://firebirdsql.org/en/documentation/");
                                    }))
                                    .item(PopupMenuItem::new("Firebird 5.0 Language Reference").on_click(|_, _, _| {
                                        open_external_url("https://firebirdsql.org/file/documentation/html/en/refdocs/fblangref50/firebird-50-language-reference.html");
                                    }))
                                    .item(PopupMenuItem::new("Firebird 4.0 Language Reference").on_click(|_, _, _| {
                                        open_external_url("https://firebirdsql.org/file/documentation/html/en/refdocs/fblangref40/firebird-40-language-reference.html");
                                    }))
                                    .item(PopupMenuItem::new("Firebird 3.0 Language Reference").on_click(|_, _, _| {
                                        open_external_url("https://firebirdsql.org/file/documentation/html/en/refdocs/fblangref30/firebird-30-language-reference.html");
                                    }))
                                    .item(PopupMenuItem::new("Firebird 2.5 Language Reference").on_click(|_, _, _| {
                                        open_external_url("https://firebirdsql.org/file/documentation/html/en/refdocs/fblangref25/firebird-25-language-reference.html");
                                    }))
                            }),
                    )
                    .child(
                        Button::new("titlebar-toggle-theme")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Contrast))
                            .accessibility_label("Theme")
                            .tooltip("Switch theme (Ctrl+Shift+T)")
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                let mut menu = menu.min_w(px(230.));
                                for entry in &builtin_themes {
                                    menu = menu.item(theme_menu_item(
                                        entry.clone(),
                                        entry.id == active_theme_id,
                                    ));
                                }
                                if !custom_themes.is_empty() {
                                    menu = menu.separator();
                                    for entry in &custom_themes {
                                        menu = menu.item(theme_menu_item(
                                            entry.clone(),
                                            entry.id == active_theme_id,
                                        ));
                                    }
                                }
                                let import_workspace = workspace.clone();
                                let export_workspace = workspace.clone();
                                let folder_workspace = workspace.clone();
                                menu.separator()
                                    .item(PopupMenuItem::new("Import Theme (.json)…").on_click(
                                        move |_, window, cx| {
                                            let _ = import_workspace.update(cx, |this, cx| {
                                                this.import_theme_from_file(window, cx);
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Export Current Theme…").on_click(
                                        move |_, window, cx| {
                                            let _ = export_workspace.update(cx, |this, cx| {
                                                this.export_active_theme(window, cx);
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Open Themes Folder").on_click(
                                        move |_, window, cx| {
                                            let _ = folder_workspace.update(cx, |this, cx| {
                                                this.open_themes_folder(window, cx);
                                            });
                                        },
                                    ))
                            }),
                    ),
            )
    }

    fn render_workspace_body(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.sidebar_collapsed && self.sidebar_animating_collapse {
            let from_w = self.sidebar_width;
            let to_w = px(0.);
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "explorer-island",
                                    islands::RADIUS,
                                    self.explorer.clone(),
                                    cx,
                                )),
                        )
                        .with_animation(
                            ("sidebar-collapse-anim", self.sidebar_anim_seq),
                            Animation::new(SIDEBAR_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| {
                                el.w(from_w + (to_w - from_w) * t)
                                    .mr(islands::HALF_GAP * (1.0 - t))
                            },
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else if self.sidebar_collapsed {
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else if self.sidebar_animating_expand {
            let from_w = px(0.);
            let to_w = self.sidebar_width;
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "explorer-island",
                                    islands::RADIUS,
                                    self.explorer.clone(),
                                    cx,
                                )),
                        )
                        .with_animation(
                            ("sidebar-expand-anim", self.sidebar_anim_seq),
                            Animation::new(SIDEBAR_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| {
                                el.w(from_w + (to_w - from_w) * t).mr(islands::HALF_GAP * t)
                            },
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else {
            let workspace = cx.weak_entity();
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div().flex_1().min_w_0().h_full().child(
                        h_resizable("workspace-split")
                            .with_state(&self.sidebar_state)
                            .with_handle_appearance(islands::gutter_handle())
                            .on_resize(move |state, _window, cx| {
                                let Some(width) = state.read(cx).sizes().first().copied() else {
                                    return;
                                };
                                let width = clamp_sidebar_width(width);
                                let _ = workspace.update(cx, |this, cx| {
                                    if this.sidebar_width != width {
                                        this.sidebar_width = width;
                                        this.mark_session_dirty(cx);
                                    }
                                });
                            })
                            .child(
                                resizable_panel()
                                    .size(self.sidebar_width)
                                    .size_range(SIDEBAR_MIN_WIDTH..SIDEBAR_MAX_WIDTH)
                                    .child(div().size_full().pr(islands::HALF_GAP).child(
                                        islands::island(
                                            "explorer-island",
                                            islands::RADIUS,
                                            self.explorer.clone(),
                                            cx,
                                        ),
                                    )),
                            )
                            .child(
                                resizable_panel().child(
                                    div()
                                        .size_full()
                                        .pl(islands::HALF_GAP)
                                        .child(self.render_center_and_copilot(cx)),
                                ),
                            ),
                    ),
                )
                .into_any_element()
        }
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        v_flex()
            .id("anvil-workspace")
            .size_full()
            .bg(islands::canvas(cx))
            .text_color(theme.foreground)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                this.open_service_picker(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewQueryConsole, window, cx| {
                this.new_query_console(window, cx);
            }))
            .on_action(cx.listener(|_: &mut Self, _: &ToggleTheme, window, cx| {
                theme::toggle_theme(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCopilot, _, cx| {
                this.toggle_copilot(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseActiveTab, window, cx| {
                this.close_active_tab_action(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ForceCloseActiveTab, window, cx| {
                this.close_active_tab_action(true, window, cx);
            }))
            .child(self.render_title_bar(cx))
            .child(self.render_workspace_body(cx))
            .child(self.status_bar.clone())
    }
}
