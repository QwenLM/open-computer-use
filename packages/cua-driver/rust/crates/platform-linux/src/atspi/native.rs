//! Native AT-SPI access over D-Bus via the `atspi` crate (zbus).
//!
//! Replaces the previous `python3 -c "import pyatspi; ..."` subprocess bridge:
//! no Python, `pyatspi`, or GObject-introspection typelibs are needed at
//! runtime. The zbus calls are async, so each public entry point drives a
//! small shared Tokio runtime via `block_on` (callers already invoke these
//! from `tokio::task::spawn_blocking`, so blocking here is safe).
//!
//! Element indices match the markdown produced by [`walk_tree`]: a depth-first,
//! pre-order traversal of the target application's windows, numbering the
//! nodes accepted by the shared [`is_indexable`] capability predicate.
//! `perform_action`, `set_value`, and `get_element_bounds` index into that same
//! ordered set.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{CoordType, Interface, ScrollType, State, StateSet};
use atspi_connection::AccessibilityConnection;

use super::cache::ElementRefetchSignature;
use super::{AtspiIdentity, AtspiNode};

/// Per-call D-Bus timeout: a single unresponsive accessible (common in large,
/// lazily-built trees like Chromium's) must not stall the whole walk.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
/// Default cooperative walk budget matching macOS/Windows `ObservationWalkBudget`.
pub const OBSERVATION_WALK_BUDGET: Duration = Duration::from_secs(5);
/// Overall backstop budget for one operation.
pub(super) const OP_TIMEOUT: Duration = Duration::from_secs(25);
/// Bounded budget for a dual-unique live stale-element refetch walk.
const REFETCH_BUDGET: Duration = Duration::from_millis(1500);
/// Maximum child count for single-RT `Accessible.GetChildren` batching on
/// non-`ManagesDescendants` containers before falling back to incremental
/// `GetChildAtIndex` cursors.
const GET_CHILDREN_BATCH_LIMIT: i32 = 512;
/// Post-write readback polling count and interval for `set_value`.
const SET_VALUE_POLL_ATTEMPTS: usize = 5;
const SET_VALUE_POLL_INTERVAL: Duration = Duration::from_millis(40);
/// Startup may run before `serve` binds its socket or MCP reads stdin. A
/// reachable but wedged accessibility bus must not hold either entry point
/// forever. The worker is deliberately left running after this readiness
/// budget so a late registry reply can still establish the process-lifetime
/// listener.
const LISTENER_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Typed error indicating that a cached `AtspiIdentity` is no longer live on
/// the accessibility bus (or could not be uniquely refetched).
#[derive(Debug)]
pub struct StaleAtspiElement(pub String);

impl std::fmt::Display for StaleAtspiElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StaleAtspiElement {}

fn is_stale_dbus_name(text: &str) -> bool {
    text.contains("UnknownObject")
        || text.contains("UnknownInterface")
        || text.contains("ServiceUnknown")
        || text.contains("NameHasNoOwner")
}

fn is_dbus_stale_fdo_error(err: &atspi::zbus::fdo::Error) -> bool {
    matches!(
        err,
        atspi::zbus::fdo::Error::UnknownObject(_)
            | atspi::zbus::fdo::Error::UnknownInterface(_)
            | atspi::zbus::fdo::Error::ServiceUnknown(_)
            | atspi::zbus::fdo::Error::NameHasNoOwner(_)
    )
}

fn is_dbus_stale_zbus_error(err: &atspi::zbus::Error) -> bool {
    match err {
        atspi::zbus::Error::MethodError(name, _, _) => is_stale_dbus_name(name.as_str()),
        atspi::zbus::Error::FDO(fdo) => is_dbus_stale_fdo_error(fdo),
        _ => is_stale_dbus_name(&err.to_string()),
    }
}

fn is_dbus_transport_zbus_error(err: &atspi::zbus::Error) -> bool {
    if is_dbus_stale_zbus_error(err) {
        return false;
    }
    if matches!(err, atspi::zbus::Error::InputOutput(_)) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("disconnected")
        || lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("noserver")
        || lower.contains("socket")
}

fn is_dbus_transport_anyhow(err: &anyhow::Error) -> bool {
    if is_stale_atspi_error(err) {
        return false;
    }
    for cause in err.chain() {
        if let Some(zerr) = cause.downcast_ref::<atspi::zbus::Error>() {
            if is_dbus_transport_zbus_error(zerr) {
                return true;
            }
        }
        let lower = cause.to_string().to_ascii_lowercase();
        if lower.contains("disconnected")
            || lower.contains("connection closed")
            || lower.contains("broken pipe")
            || lower.contains("unexpected eof")
            || lower.contains("org.freedesktop.dbus.error.noserver")
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `err` represents a stale AT-SPI element — either a
/// typed [`StaleAtspiElement`] or a D-Bus `UnknownObject`, `UnknownInterface`,
/// or `ServiceUnknown` error anywhere in the error chain.
pub fn is_stale_atspi_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if cause.downcast_ref::<StaleAtspiElement>().is_some() {
            return true;
        }
        if let Some(zerr) = cause.downcast_ref::<atspi::zbus::Error>() {
            if is_dbus_stale_zbus_error(zerr) {
                return true;
            }
        }
        if let Some(fdo) = cause.downcast_ref::<atspi::zbus::fdo::Error>() {
            if is_dbus_stale_fdo_error(fdo) {
                return true;
            }
        }
        if is_stale_dbus_name(&cause.to_string()) {
            return true;
        }
    }
    false
}

/// Optional window-scoped refetch context passed to direct-identity operations
/// so stale D-Bus objects can recover ONLY when their structural signature is
/// unique in both the cached snapshot and a bounded live walk.
#[derive(Clone, Debug, Default)]
pub struct RefetchContext {
    pub xid: u64,
    pub unique_signature: Option<ElementRefetchSignature>,
}

/// Run `fut` with [`CALL_TIMEOUT`]; `None` on timeout so the caller can skip
/// the node and keep walking rather than blocking forever.
async fn call<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout(CALL_TIMEOUT, fut).await.ok()
}

async fn before_snapshot_deadline<T>(
    deadline: tokio::time::Instant,
    work: impl std::future::Future<Output = T>,
) -> std::result::Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout_at(deadline, work).await
}

/// Drive an AT-SPI op `work` on the runtime, bounded by [`OP_TIMEOUT`].
///
/// Individual interface calls are each bounded by [`call`], and `app_for_pid` /
/// `collect_visited` carry their own deadlines — but not every internal await is
/// wrapped (e.g. the EditableText writes in `write_into_editable`, the proxy
/// builds in `app_for_pid`), and an app that holds a modal grab can leave one of
/// those unwrapped round-trips pending indefinitely. `walk_tree` already guards
/// itself this way; this helper applies the same backstop to every other public
/// entry point so a modal/wedged app can never hang the caller (the daemon, an
/// MCP client) past OP_TIMEOUT (#1936). Input callers preserve dispatch state
/// across that timeout so an unanswered write cannot trigger another input.
fn bounded<T>(
    work: impl std::future::Future<Output = Result<T>>,
    on_timeout: impl FnOnce() -> Result<T>,
) -> Result<T> {
    runtime().block_on(async move {
        match tokio::time::timeout(OP_TIMEOUT, work).await {
            Ok(r) => r,
            Err(_) => on_timeout(),
        }
    })
}

#[derive(Debug, thiserror::Error)]
#[error("AT-SPI input was dispatched but not confirmed; observe before retrying")]
struct InputDispatched;

#[derive(Default)]
struct InputAttempt {
    dispatched: Cell<bool>,
}

impl InputAttempt {
    fn dispatch(&self) {
        self.dispatched.set(true);
    }

    fn finish<T>(&self, result: Result<T>) -> Result<T> {
        if self.dispatched.get() {
            result.context(InputDispatched)
        } else {
            result
        }
    }
}

pub(crate) fn input_was_dispatched(error: &anyhow::Error) -> bool {
    error.downcast_ref::<InputDispatched>().is_some()
}

/// Emit a one-line diagnostic to stderr when `CUA_ATSPI_DEBUG` is set. The
/// driver's stderr is surfaced in the test logs, so this is how we see what the
/// native walk actually found in CI.
fn dbg_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("CUA_ATSPI_DEBUG").is_some())
}
macro_rules! dlog {
    ($($arg:tt)*) => {
        if dbg_enabled() { eprintln!("[cua-atspi] {}", format!($($arg)*)); }
    };
}

/// Shared multi-threaded Tokio runtime for the blocking AT-SPI entry points.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("build AT-SPI tokio runtime")
    })
}

static SHARED_CONNECTION: tokio::sync::Mutex<Option<AccessibilityConnection>> =
    tokio::sync::Mutex::const_new(None);

/// Keep one AT-SPI connection and registry registration alive for the daemon
/// lifetime, reconnecting automatically if the D-Bus transport drops. WebKitGTK
/// only publishes its WebProcess accessibility subtree while the registry
/// reports an interested listener.
async fn shared_connection() -> Result<AccessibilityConnection> {
    let mut guard = SHARED_CONNECTION.lock().await;
    if let Some(conn) = guard.as_ref() {
        return Ok(conn.clone());
    }
    let conn = AccessibilityConnection::new()
        .await
        .map_err(|error| anyhow!("AT-SPI connect failed: {error}"))?;
    if let Err(error) = conn.add_registry_event::<atspi::ObjectEvents>().await {
        dlog!("AT-SPI object-event registration failed: {error}");
    }
    *guard = Some(conn.clone());
    Ok(conn)
}

/// Drop the cached AT-SPI connection and owner-PID cache so the next call
/// establishes a fresh D-Bus transport.
async fn reset_shared_connection() {
    let mut guard = SHARED_CONNECTION.lock().await;
    *guard = None;
    clear_owner_pid_cache();
}

async fn reset_connection_if_transport_error(err: &anyhow::Error) -> bool {
    if is_dbus_transport_anyhow(err) {
        dlog!("AT-SPI D-Bus transport error ({err:#}); dropping cached connection");
        reset_shared_connection().await;
        true
    } else {
        false
    }
}

/// Small bounded cache mapping D-Bus unique names (`:1.42`) to their Unix PID.
/// Unique bus names are never reassigned to a different connection on the same
/// bus daemon, so caching eliminates per-action `GetConnectionUnixProcessID`
/// round-trips while entries are evicted on `ServiceUnknown` / bus reconnect.
fn owner_pid_cache() -> &'static Mutex<HashMap<String, u32>> {
    static CACHE: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn clear_owner_pid_cache() {
    if let Ok(mut map) = owner_pid_cache().lock() {
        map.clear();
    }
}

fn evict_owner_pid(owner: &str) {
    if let Ok(mut map) = owner_pid_cache().lock() {
        map.remove(owner);
    }
}

fn cache_owner_pid(owner: &str, pid: u32) {
    if let Ok(mut map) = owner_pid_cache().lock() {
        if map.len() >= 256 && !map.contains_key(owner) {
            map.clear();
        }
        map.insert(owner.to_owned(), pid);
    }
}

fn cached_owner_pid(owner: &str) -> Option<u32> {
    owner_pid_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(owner).copied())
}

/// Returns `true` if `candidate` is `ancestor` or a child/descendant process
/// of `ancestor` (checked via `/proc/<pid>/stat` PPID chain, bounded to 8 hops,
/// so WebKitGTK's WebProcess peer is accepted for its parent browser PID).
fn is_same_or_descendant_pid(candidate: u32, ancestor: u32) -> bool {
    if candidate == ancestor {
        return true;
    }
    let mut current = candidate;
    for _ in 0..8 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else {
            return false;
        };
        // Field 2 is `(comm)` which may contain spaces/parens; find the last `)`.
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            return false;
        };
        // Fields after `)`: state (0), ppid (1).
        let Some(ppid) = after_comm
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return false;
        };
        if ppid == 0 || ppid == current {
            return false;
        }
        if ppid == ancestor {
            return true;
        }
        current = ppid;
    }
    false
}

/// Verify that `unique_owner` still belongs to `expected_pid` (or its child
/// WebProcess), using the small cached `GetConnectionUnixProcessID` map.
async fn verify_unique_owner_pid(
    conn: &AccessibilityConnection,
    unique_owner: &str,
    expected_pid: u32,
) -> Result<()> {
    if let Some(owner_pid) = cached_owner_pid(unique_owner) {
        if is_same_or_descendant_pid(owner_pid, expected_pid) {
            return Ok(());
        }
        return Err(StaleAtspiElement(format!(
            "AT-SPI owner {unique_owner} belongs to pid {owner_pid}, not {expected_pid}"
        ))
        .into());
    }

    let dbus = atspi::zbus::fdo::DBusProxy::new(conn.connection())
        .await
        .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;
    let bus_name = atspi::zbus::names::BusName::try_from(unique_owner.to_owned())
        .map_err(|e| StaleAtspiElement(format!("invalid AT-SPI owner {unique_owner:?}: {e}")))?;
    match call(dbus.get_connection_unix_process_id(bus_name)).await {
        Some(Ok(owner_pid)) => {
            cache_owner_pid(unique_owner, owner_pid);
            if is_same_or_descendant_pid(owner_pid, expected_pid) {
                Ok(())
            } else {
                Err(StaleAtspiElement(format!(
                    "AT-SPI owner {unique_owner} belongs to pid {owner_pid}, not {expected_pid}"
                ))
                .into())
            }
        }
        Some(Err(err)) => {
            let zerr: atspi::zbus::Error = err.into();
            if is_dbus_stale_zbus_error(&zerr) {
                evict_owner_pid(unique_owner);
                Err(StaleAtspiElement(format!(
                    "stale AT-SPI owner {unique_owner}: {zerr}"
                ))
                .into())
            } else {
                let aerr = anyhow!("GetConnectionUnixProcessID failed for {unique_owner}: {zerr}");
                let _ = reset_connection_if_transport_error(&aerr).await;
                Err(aerr)
            }
        }
        None => Err(anyhow!(
            "GetConnectionUnixProcessID timed out for {unique_owner}"
        )),
    }
}

fn classify_zbus_error<E: std::error::Error + Send + Sync + 'static>(
    context: &str,
    identity: &AtspiIdentity,
    err: E,
) -> anyhow::Error {
    let text = err.to_string();
    if text.contains("ServiceUnknown") || text.contains("NameHasNoOwner") {
        evict_owner_pid(&identity.unique_owner);
    }
    let wrapped: anyhow::Error = err.into();
    if is_stale_atspi_error(&wrapped) {
        StaleAtspiElement(format!(
            "stale AT-SPI element {}{} ({context}): {text}",
            identity.unique_owner, identity.object_path
        ))
        .into()
    } else {
        wrapped.context(format!("{context}"))
    }
}

fn map_proxy_error<E: std::error::Error + Send + Sync + 'static>(
    context: &str,
    identity: Option<&AtspiIdentity>,
    err: E,
) -> anyhow::Error {
    match identity {
        Some(id) => classify_zbus_error(context, id, err),
        None => anyhow!("{context}: {err}"),
    }
}

/// Build an `AccessibleProxy` directly from a cached `AtspiIdentity` after
/// verifying `unique_owner` still belongs to `pid`. Keeps `CacheProperties::No`
/// for Qt5 safety.
async fn direct_accessible_for<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    identity: &AtspiIdentity,
) -> Result<AccessibleProxy<'a>> {
    verify_unique_owner_pid(conn, &identity.unique_owner, pid).await?;
    let oref = RawObjectRef {
        name: identity.unique_owner.clone(),
        path: identity.object_path.clone(),
    };
    accessible_for(conn, &oref).await
}

/// Establish the process-lifetime listener before accessibility-aware apps are
/// launched. Idempotent; later calls reuse the same connection.
pub fn ensure_listener_active() -> Result<()> {
    wait_for_listener_startup(LISTENER_STARTUP_TIMEOUT, || {
        runtime().block_on(async { shared_connection().await.map(|_| ()) })
    })
}

fn wait_for_listener_startup(
    timeout: Duration,
    connect: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("cua-atspi-listener".into())
        .spawn(move || {
            let _ = completed_tx.send(connect());
        })
        .map_err(|error| anyhow!("could not spawn AT-SPI listener initialization: {error}"))?;

    match completed_rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow!(
            "AT-SPI listener initialization did not complete within {} ms; continuing in the background",
            timeout.as_millis()
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(anyhow!("AT-SPI listener initialization thread panicked"))
        }
    }
}

#[cfg(test)]
mod listener_startup_tests {
    use super::wait_for_listener_startup;
    use anyhow::anyhow;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn healthy_listener_initialization_completes_before_readiness_returns() {
        let initialized = Arc::new(AtomicBool::new(false));
        let initialized_in_worker = initialized.clone();

        wait_for_listener_startup(Duration::from_secs(1), move || {
            initialized_in_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect("healthy listener startup");

        assert!(initialized.load(Ordering::SeqCst));
    }

    #[test]
    fn unreachable_listener_initialization_returns_its_error() {
        let error = wait_for_listener_startup(Duration::from_secs(1), || {
            Err(anyhow!("synthetic AT-SPI connection failure"))
        })
        .expect_err("unreachable listener must fail");

        assert!(error
            .to_string()
            .contains("synthetic AT-SPI connection failure"));
    }

    #[test]
    fn stalled_listener_is_bounded_and_keeps_initializing_in_background() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_in_worker = gate.clone();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_in_worker = completed.clone();
        let started_at = Instant::now();

        let error = wait_for_listener_startup(Duration::from_millis(50), move || {
            let (lock, ready) = &*gate_in_worker;
            let released = lock.lock().expect("listener gate lock");
            drop(
                ready
                    .wait_while(released, |released| !*released)
                    .expect("listener gate wait"),
            );
            completed_in_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect_err("stalled listener must exceed the readiness budget");

        assert!(error.to_string().contains("continuing in the background"));
        assert!(
            started_at.elapsed() < Duration::from_secs(1),
            "stalled initialization exceeded its bounded wait"
        );
        let (lock, ready) = &*gate;
        *lock.lock().expect("release listener gate") = true;
        ready.notify_one();

        let completion_deadline = Instant::now() + Duration::from_secs(1);
        while !completed.load(Ordering::SeqCst) && Instant::now() < completion_deadline {
            std::thread::yield_now();
        }
        assert!(
            completed.load(Ordering::SeqCst),
            "timed-out initialization worker was not allowed to finish"
        );
    }
}

/// A node discovered during the pre-order walk, with its proxy retained so the
/// per-index operations can act on it without re-walking the tree.
struct Visited<'a> {
    depth: usize,
    role: String,
    /// Display text: the accessible `name`, or — for editable/text widgets that
    /// expose no name — the Text-interface content (where typed text lives).
    name: String,
    description: Option<String>,
    value: Option<String>,
    checked: Option<bool>,
    enabled: Option<bool>,
    selected: Option<bool>,
    expanded: Option<bool>,
    selectable: bool,
    accessible_id: Option<String>,
    aria_role: Option<String>,
    url: Option<String>,
    min_value: Option<f64>,
    max_value: Option<f64>,
    actions: Vec<String>,
    has_editable: bool,
    has_value: bool,
    has_component: bool,
    focused: bool,
    /// True when an ancestor is a web document (e.g. role "document web"),
    /// i.e. this node is page content rather than browser chrome.
    in_web_doc: bool,
    /// Position of the application top-level (frame/window) this node descends
    /// from, in `app.get_children()` order. AT-SPI exposes one application per
    /// process, so a multi-window app publishes every window's controls in one
    /// tree; this is what lets a caller that named an exact native window prove
    /// which of those windows a node actually lives in.
    frame_ordinal: usize,
    identity: Option<AtspiIdentity>,
    acc: AccessibleProxy<'a>,
}

#[derive(Debug)]
struct WalkStatus {
    complete: bool,
    truncated: bool,
    incomplete_notes: Vec<String>,
}

impl WalkStatus {
    fn complete() -> Self {
        Self {
            complete: true,
            truncated: false,
            incomplete_notes: Vec::new(),
        }
    }

    fn incomplete(&mut self, note: &'static str) {
        self.complete = false;
        if !self
            .incomplete_notes
            .iter()
            .any(|existing| existing == note)
        {
            self.incomplete_notes.push(note.into());
        }
    }

    fn truncate(&mut self, note: &'static str) {
        self.truncated = true;
        self.incomplete(note);
    }
}

/// Role names that denote embedded web/document content. An editable beneath
/// one of these is page content (the field a user means when typing into a
/// background browser) rather than browser chrome like the address bar.
fn is_document_role(role: &str) -> bool {
    let r = role.to_ascii_lowercase();
    r.contains("document") || r == "embedded"
}

fn is_web_process_bus(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("webkit") || name.contains("webprocess")
}

/// Build an `AccessibleProxy` for an arbitrary (bus name, path) in the tree.
/// Uses owned `String`s for destination/path so the resulting `BusName`/
/// `ObjectPath` are `'static` and the proxy borrows only the connection.
///
/// `cache_properties(No)` is load-bearing, not just an optimization: with the
/// zbus default (`Lazily`) the first property read on the proxy — our
/// `acc.name()` during the walk — makes zbus issue
/// `org.freedesktop.DBus.Properties.GetAll` (one argument: the interface name)
/// to warm the cache. Qt5's AT-SPI bridge (`AtSpiAdaptor::handleMessage`)
/// assumes every Properties call is `Get`/`Set` and unconditionally reads
/// `message.arguments().at(1)`; for a one-argument `GetAll` that index is out
/// of range, so the following `QVariant::toString()` dereferences garbage and
/// the Qt5 app *segfaults* (observed crash: `libQt5Core` via
/// `AtSpiAdaptor::handleMessage`). Qt6's bridge handles `GetAll`, which is why
/// only Qt5 crashed. Forcing `No` makes zbus issue per-property `Get` calls
/// (two arguments) instead, which Qt5 handles correctly — so the Qt5 window can
/// be walked and written without killing the app. Other toolkits are
/// unaffected (they already tolerate `GetAll`), and the sub-interface proxies
/// from `proxies()` already use `CacheProperties::No`.
async fn accessible_for<'a>(
    conn: &'a AccessibilityConnection,
    oref: &RawObjectRef,
) -> Result<AccessibleProxy<'a>> {
    AccessibleProxy::builder(conn.connection())
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(oref.name.clone())
        .map_err(|e| anyhow!("bad a11y destination: {e}"))?
        .path(oref.path.clone())
        .map_err(|e| anyhow!("bad a11y path: {e}"))?
        .build()
        .await
        .map_err(|e| anyhow!("AccessibleProxy build failed: {e}"))
}

/// AT-SPI's `(so)` object references are documented as unique bus names, but
/// WebKitGTK uses its well-known WebProcess name for the embedded web tree.
/// Keep the wire values as strings while walking so zbus does not reject that
/// validly addressable well-known name before we can call it.
#[derive(Clone, Debug)]
struct RawObjectRef {
    name: String,
    path: String,
}

impl RawObjectRef {
    fn from_atspi(oref: &atspi::ObjectRefOwned) -> Option<Self> {
        Some(Self {
            name: oref.name_as_str()?.to_owned(),
            path: oref.path_as_str().to_owned(),
        })
    }
}

async fn canonical_unique_owner(
    dbus: &atspi::zbus::fdo::DBusProxy<'_>,
    name: &str,
) -> Option<String> {
    if name.starts_with(':') {
        return Some(name.to_owned());
    }
    let bus_name = atspi::zbus::names::BusName::try_from(name.to_owned()).ok()?;
    call(dbus.get_name_owner(bus_name))
        .await
        .and_then(Result::ok)
        .map(|owner| owner.to_string())
}

async fn raw_accessible_proxy<'a>(
    conn: &'a atspi::zbus::Connection,
    oref: &RawObjectRef,
) -> Result<atspi::zbus::Proxy<'a>> {
    atspi::zbus::proxy::Builder::new(conn)
        .destination(oref.name.clone())
        .map_err(|e| anyhow!("bad Accessible destination: {e}"))?
        .path(oref.path.clone())
        .map_err(|e| anyhow!("bad Accessible path: {e}"))?
        .interface("org.a11y.atspi.Accessible")
        .map_err(|e| anyhow!("bad Accessible interface: {e}"))?
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| anyhow!("Accessible proxy unavailable: {e}"))
}

async fn raw_children(
    conn: &atspi::zbus::Connection,
    oref: &RawObjectRef,
) -> Result<Vec<RawObjectRef>> {
    let proxy = raw_accessible_proxy(conn, oref).await?;
    let refs: Vec<(String, atspi::zbus::zvariant::OwnedObjectPath)> = proxy
        .call("GetChildren", &())
        .await
        .map_err(|e| anyhow!("Accessible.GetChildren failed: {e}"))?;
    Ok(refs
        .into_iter()
        .map(|(name, path)| RawObjectRef {
            name,
            path: path.to_string(),
        })
        .collect())
}

/// Read one child without deserializing the bus-name field as a
/// `UniqueName`. WebKitGTK's embedded WebProcess exposes a well-known name
/// containing a UUID; D-Bus can address it, but the stricter AT-SPI wrapper
/// rejects it as an invalid unique name.
async fn raw_child(
    conn: &atspi::zbus::Connection,
    oref: &RawObjectRef,
    index: i32,
) -> Result<RawObjectRef> {
    let proxy = raw_accessible_proxy(conn, oref).await?;
    let (name, path): (String, atspi::zbus::zvariant::OwnedObjectPath) = proxy
        .call("GetChildAtIndex", &(index,))
        .await
        .map_err(|e| anyhow!("Accessible.GetChildAtIndex failed: {e}"))?;
    Ok(RawObjectRef {
        name,
        path: path.to_string(),
    })
}

/// Read AT-SPI action names via `NActions` + concurrent `GetName(i)` calls.
///
/// Deliberately avoids `Action.GetActions` (`a(sss)`): older `at-spi2-atk` /
/// Chromium bridges have a libdbus marshaling bug when serializing `a(sss)`
/// structs that triggers `abort()` inside the target application process.
/// Pipelining `GetName(0..n)` concurrently preserves both single-wave latency
/// and the original AT-SPI action index order for `DoAction(i)`.
async fn read_action_names(ap: &atspi::proxy::action::ActionProxy<'_>) -> Vec<String> {
    let n = call(ap.n_actions()).await.and_then(|r| r.ok()).unwrap_or(0);
    let count = n.clamp(0, 64) as usize;
    let get = |i: usize| async move {
        call(ap.get_name(i as i32))
            .await
            .and_then(|result| result.ok())
            .unwrap_or_default()
    };
    match count {
        0 => Vec::new(),
        1 => vec![get(0).await],
        2 => {
            let (a, b) = tokio::join!(get(0), get(1));
            vec![a, b]
        }
        3 => {
            let (a, b, c) = tokio::join!(get(0), get(1), get(2));
            vec![a, b, c]
        }
        4 => {
            let (a, b, c, d) = tokio::join!(get(0), get(1), get(2), get(3));
            vec![a, b, c, d]
        }
        _ => {
            let mut actions = Vec::with_capacity(count);
            for i in 0..count {
                actions.push(get(i).await);
            }
            actions
        }
    }
}

fn is_hypertext_container_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "frame"
            | "window"
            | "dialog"
            | "alert"
            | "panel"
            | "filler"
            | "section"
            | "grouping"
            | "scroll pane"
            | "menu bar"
            | "tool bar"
            | "status bar"
            | "document web"
            | "document frame"
            | "document"
            | "landmark"
            | "list"
            | "list box"
            | "table"
            | "table row"
            | "tree"
            | "tree table"
            | "page tab list"
            | "menu"
            | "popup menu"
            | "redundant object"
            | "unknown"
    )
}

/// Decide whether to query `org.a11y.atspi.Text` during a tree walk.
///
/// Editable controls always read `Text`. Non-editable structural containers
/// that already have children expose AT-SPI Hypertext embedded-object
/// placeholders (`U+FFFC`) and child text concatenations; skipping `Text` on
/// them avoids redundant D-Bus RPCs and prevents placeholder strings from
/// defeating layout-wrapper collapse in projection.
fn should_read_text_interface(
    role_lower: &str,
    has_text: bool,
    has_editable: bool,
    child_count: i32,
) -> bool {
    if !has_text || role_lower.contains("password") {
        return false;
    }
    if has_editable {
        return true;
    }
    !(child_count > 0 && is_hypertext_container_role(role_lower))
}

/// Strip AT-SPI Hypertext embedded-object replacement characters (`U+FFFC`)
/// from non-editable labels/text and trim surrounding whitespace.
fn strip_embedded_object_placeholders(raw: &str) -> String {
    raw.replace('\u{FFFC}', "").trim().to_owned()
}

/// Compare two non-editable strings ignoring Unicode whitespace differences
/// so accessible labels and `Text` readouts differing only by spacing do not
/// emit redundant `value="..."` fields.
fn same_non_whitespace_text(left: &str, right: &str) -> bool {
    left.chars()
        .filter(|ch| !ch.is_whitespace())
        .eq(right.chars().filter(|ch| !ch.is_whitespace()))
}

fn should_read_accessible_attributes(
    role_lower: &str,
    in_web_doc: bool,
    has_action: bool,
    has_editable: bool,
    has_value: bool,
    selectable: bool,
) -> bool {
    if in_web_doc || is_document_role(role_lower) || has_action || has_editable || has_value || selectable {
        return true;
    }
    matches!(
        role_lower,
        "panel"
            | "section"
            | "grouping"
            | "dialog"
            | "alert"
            | "frame"
            | "window"
            | "entry"
            | "text"
            | "push button"
            | "button"
            | "check box"
            | "checkbox"
            | "radio button"
            | "toggle button"
            | "combo box"
            | "link"
            | "list item"
            | "tree item"
            | "menu item"
            | "page tab"
            | "tab"
            | "slider"
            | "spin button"
            | "heading"
            | "tool bar"
            | "status bar"
    )
}

/// Resolve the process id behind an application accessible's D-Bus name.
async fn pid_of(
    dbus: &atspi::zbus::fdo::DBusProxy<'_>,
    oref: &atspi::ObjectRefOwned,
) -> Option<u32> {
    let bus = atspi::zbus::names::BusName::try_from(oref.name_as_str()?.to_owned()).ok()?;
    dbus.get_connection_unix_process_id(bus).await.ok()
}

/// Keep the first matching application as a compatibility fallback, but allow
/// a later registration with a real child tree to win. Some Qt processes
/// publish an empty application object before their populated one (#2678,
/// #2706).
struct ApplicationSelection<T> {
    target_pid: u32,
    fallback: Option<T>,
    populated: Vec<T>,
}

impl<T> ApplicationSelection<T> {
    fn new(target_pid: u32) -> Self {
        Self {
            target_pid,
            fallback: None,
            populated: Vec::new(),
        }
    }

    fn matches_pid(&self, candidate_pid: Option<u32>) -> bool {
        candidate_pid == Some(self.target_pid)
    }

    /// Retain every populated exact-PID candidate so resolution can reject an
    /// ambiguous registry instead of silently choosing whichever entry sorted
    /// first. The first childless candidate remains the compatibility fallback
    /// for applications that genuinely expose no top-level accessibles.
    fn consider_matching(&mut self, candidate: T, has_children: bool) {
        if has_children {
            self.populated.push(candidate);
        } else if self.fallback.is_none() {
            self.fallback = Some(candidate);
        }
    }

    fn into_selected(mut self) -> std::result::Result<Option<T>, usize> {
        match self.populated.len() {
            0 => Ok(self.fallback),
            1 => Ok(self.populated.pop()),
            count => Err(count),
        }
    }
}

/// Locate the application accessible whose backing process is `pid`.
async fn app_for_pid<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<AccessibleProxy<'a>>> {
    let zconn = conn.connection();
    // Every AT-SPI round-trip below can block on an app whose main loop isn't
    // servicing D-Bus — most commonly one holding a modal grab (an "Add/Edit/
    // Preferences" dialog). Without a bound, `GetConnectionUnixProcessID` stalls
    // on the zbus default (~25s) per such app, which made get_window_state and
    // type_text hang on real apps (#1936). Bound each step with CALL_TIMEOUT and
    // skip/return instead of stalling — for type_text this returns fast so the
    // tool falls back to XTEST, which still types into the focused dialog field.
    let root = match call(conn.root_accessible_on_registry()).await {
        Some(Ok(r)) => r,
        Some(Err(e)) => return Err(anyhow!("registry root unavailable: {e}")),
        None => {
            dlog!("registry root lookup timed out");
            return Ok(None);
        }
    };
    let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
        .await
        .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;

    let apps = match call(root.get_children()).await {
        Some(r) => r.unwrap_or_default(),
        None => {
            dlog!("registry get_children timed out");
            return Ok(None);
        }
    };
    dlog!(
        "registry root has {} application(s); seeking pid {pid}",
        apps.len()
    );
    let mut selection = ApplicationSelection::new(pid);
    for child in apps {
        // A modal-grabbed app can't answer the pid query; skip it after
        // CALL_TIMEOUT rather than blocking the whole walk on it.
        let cpid = match call(pid_of(&dbus, &child)).await {
            Some(p) => p,
            None => {
                dlog!(
                    "  pid_of timed out for bus={:?}, skipping",
                    child.name_as_str()
                );
                continue;
            }
        };
        dlog!("  app bus={:?} pid={:?}", child.name_as_str(), cpid);
        if !selection.matches_pid(cpid) {
            continue;
        }
        let child = match RawObjectRef::from_atspi(&child) {
            Some(child) => child,
            None => continue,
        };
        let app = match call(accessible_for(conn, &child)).await {
            Some(Ok(app)) => app,
            Some(Err(error)) => {
                dlog!("  accessible_for failed for pid {pid}: {error:#}");
                continue;
            }
            None => {
                dlog!("  accessible_for timed out for pid {pid}");
                continue;
            }
        };
        let has_children = match call(app.get_children()).await {
            Some(Ok(children)) => !children.is_empty(),
            Some(Err(error)) => {
                dlog!("  get_children failed for pid {pid}: {error:#}");
                false
            }
            None => {
                dlog!("  get_children timed out for pid {pid}");
                false
            }
        };
        dlog!("  matching app has_children={has_children}");
        selection.consider_matching(app, has_children);
    }
    match selection.into_selected() {
        Ok(Some(app)) => Ok(Some(app)),
        Ok(None) => {
            dlog!("no application accessible matched pid {pid}");
            Ok(None)
        }
        Err(count) => Err(anyhow!(
            "ambiguous AT-SPI application selection for pid {pid}: \
             {count} populated application accessibles matched"
        )),
    }
}

/// Depth-first, pre-order walk of an application's windows. Mirrors the old
/// pyatspi `walk`/`collect` traversal so element indices stay stable.
#[allow(dead_code)]
async fn collect_visited<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<Vec<Visited<'a>>>> {
    collect_visited_bounded(conn, pid, 0, None, None)
        .await
        .map(|walked| walked.map(|(visited, _, _)| visited))
}

/// Screen-space distance between an AT-SPI frame's extents and a native
/// window's geometry. Lower is a better correspondence; `None` when the frame
/// reports no usable extents.
fn frame_geometry_distance(
    frame: (i32, i32, i32, i32),
    window: &crate::x11::WindowInfo,
) -> Option<u64> {
    let (fx, fy, fw, fh) = frame;
    if fw <= 0 || fh <= 0 {
        return None;
    }
    let dx = i64::from(fx) - i64::from(window.x);
    let dy = i64::from(fy) - i64::from(window.y);
    let dw = i64::from(fw) - i64::from(window.width);
    let dh = i64::from(fh) - i64::from(window.height);
    Some(dx.unsigned_abs() + dy.unsigned_abs() + dw.unsigned_abs() + dh.unsigned_abs())
}

/// Server-side decorations offset a frame's reported origin from the native
/// window's outer geometry, so an exact match is not required. The correlation
/// must still be unambiguous: the best candidate has to be within this budget
/// AND beat the runner-up by [`FRAME_MATCH_MARGIN_PX`].
const FRAME_MATCH_TOLERANCE_PX: u64 = 160;

/// How decisively the best frame must beat the second-best. Two windows of
/// genuinely similar geometry are not disambiguated by this heuristic, and a
/// caller that needs proof of window identity must get a refusal instead of a
/// coin flip.
const FRAME_MATCH_MARGIN_PX: u64 = 24;

/// Pick the unique application top-level that corresponds to native window
/// `xid`, or `None` when the correspondence cannot be proven.
///
/// AT-SPI publishes one application per process: every window of a multi-window
/// app shares a single tree, and the protocol exposes no window handle to join
/// on. Geometry is the available bridge — `Component.GetExtents` in screen
/// coordinates against the X11 outer geometry the caller already named. This
/// refuses ties rather than guessing, because callers use the result to decide
/// which window they are about to act inside.
fn correlate_frame_to_window(
    candidates: &[(usize, (i32, i32, i32, i32))],
    window: &crate::x11::WindowInfo,
) -> Option<usize> {
    let mut scored: Vec<(u64, usize)> = candidates
        .iter()
        .filter_map(|(ordinal, extents)| {
            frame_geometry_distance(*extents, window).map(|distance| (distance, *ordinal))
        })
        .collect();
    scored.sort_by_key(|(distance, ordinal)| (*distance, *ordinal));
    let (best_distance, best_ordinal) = *scored.first()?;
    if best_distance > FRAME_MATCH_TOLERANCE_PX {
        return None;
    }
    if let Some((runner_up, _)) = scored.get(1) {
        if runner_up.saturating_sub(best_distance) < FRAME_MATCH_MARGIN_PX {
            return None;
        }
    }
    Some(best_ordinal)
}

fn correlate_frame_by_title(
    candidates: &[(usize, String)],
    windows: &[crate::x11::WindowInfo],
    window: &crate::x11::WindowInfo,
) -> Option<usize> {
    if window.title.trim().is_empty()
        || windows.iter().filter(|w| w.title == window.title).count() != 1
    {
        return None;
    }
    let mut matches = candidates
        .iter()
        .filter(|(_, title)| title == &window.title);
    let (ordinal, _) = matches.next()?;
    matches.next().is_none().then_some(*ordinal)
}

/// Resolve native window `xid` to the ordinal of the application top-level that
/// renders it, or `None` when that cannot be proven. `None` means the walk stays
/// application-wide: callers that merely want a tree carry on, and callers that
/// need window identity must refuse.
async fn resolve_window_frame(
    conn: &AccessibilityConnection,
    pid: u32,
    xid: u64,
    seeds: &[RawObjectRef],
) -> Option<usize> {
    if seeds.len() == 1 {
        // One top-level: the caller's window is the only thing this
        // application could be showing, and no geometry round-trip can make
        // that more certain.
        return Some(0);
    }
    let windows = crate::x11::list_windows(Some(pid));
    let window = windows.iter().find(|candidate| candidate.xid == xid)?;
    let gtk4_x11 = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .is_ok_and(|maps| maps.contains("libgtk-4.so"));
    let mut candidates: Vec<(usize, (i32, i32, i32, i32))> = Vec::new();
    let mut titles = Vec::new();
    let mut titles_complete = true;
    for (ordinal, oref) in seeds.iter().enumerate() {
        let Some(Ok(acc)) = call(accessible_for(conn, oref)).await else {
            titles_complete = false;
            continue;
        };
        // Menus, tooltips and other transients are top-level accessibles too;
        // only real windows can correspond to a native window id.
        let role = match call(acc.get_role_name()).await {
            Some(Ok(role)) => role,
            _ => {
                titles_complete = false;
                continue;
            }
        };
        if !matches!(
            role.as_str(),
            "frame" | "window" | "dialog" | "alert" | "file chooser"
        ) {
            continue;
        }
        if gtk4_x11 {
            match call(acc.name()).await {
                Some(Ok(name)) => titles.push((ordinal, name)),
                _ => titles_complete = false,
            }
            continue;
        }
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            continue;
        };
        let Some(Ok(component)) = call(proxies.component()).await else {
            continue;
        };
        if let Some(Ok(extents)) = call(component.get_extents(CoordType::Screen)).await {
            candidates.push((ordinal, extents));
        }
    }
    // GTK4 reports window-local Screen extents and excludes the X11 shadow,
    // so geometry cannot correlate its top-levels. Require a unique title on
    // both sides of the same-PID window list instead.
    let resolved = if gtk4_x11 {
        titles_complete
            .then(|| correlate_frame_by_title(&titles, &windows, window))
            .flatten()
    } else {
        correlate_frame_to_window(&candidates, window)
    };
    if resolved.is_none() {
        dlog!(
            "could not correlate xid {xid} to one of pid {pid}'s {} top-level frame(s); \
             walk stays application-scoped",
            seeds.len()
        );
    }
    resolved
}

fn hidden_native_menu(role: &str, state: Option<&StateSet>, in_web_doc: bool) -> bool {
    !in_web_doc
        && matches!(
            role,
            "menu" | "menu item" | "check menu item" | "radio menu item"
        )
        && state.is_some_and(|state| {
            !state.contains(State::Showing)
                && !state.contains(State::Focused)
                && !state.contains(State::Selected)
                && !state.contains(State::Expanded)
        })
}

struct WalkEntry {
    object: RawObjectRef,
    depth: usize,
    in_web_doc: bool,
    frame_ordinal: usize,
    children: Option<std::ops::Range<i32>>,
}

/// `collect_visited` with caller-supplied caps.
/// - `max_elements = None` keeps the historical 5 000-node budget.
/// - `max_depth = None` keeps depth uncapped (the historical behaviour);
///   `Some(d)` skips enqueueing children whose depth would exceed `d`.
/// Issue #22865: caps protect against Electron / large web apps that produce
/// 10k+ element trees and blow context windows.
async fn collect_visited_bounded<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> Result<Option<(Vec<Visited<'a>>, Option<usize>, WalkStatus)>> {
    collect_visited_until(
        conn,
        pid,
        xid,
        max_elements,
        max_depth,
        tokio::time::Instant::now() + OP_TIMEOUT,
    )
    .await
}

struct WalkProgress<'a> {
    visited: Vec<Visited<'a>>,
    scoped_frame: Option<usize>,
    status: WalkStatus,
}

async fn collect_visited_until<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    deadline: tokio::time::Instant,
) -> Result<Option<(Vec<Visited<'a>>, Option<usize>, WalkStatus)>> {
    // Keep completed nodes outside the cancellable future. A slow later node
    // must not discard the useful prefix or turn it into a complete snapshot.
    let mut progress = WalkProgress {
        visited: Vec::new(),
        scoped_frame: None,
        status: WalkStatus::complete(),
    };
    match before_snapshot_deadline(
        deadline,
        collect_visited_into(
            conn,
            pid,
            xid,
            max_elements,
            max_depth,
            deadline,
            &mut progress,
        ),
    )
    .await
    {
        Ok(result) => {
            if !result? {
                return Ok(None);
            }
        }
        Err(_) => progress.status.truncate("walk_deadline_reached"),
    }
    dlog!("walked pid {pid}: {} node(s)", progress.visited.len());
    Ok(Some((
        progress.visited,
        progress.scoped_frame,
        progress.status,
    )))
}

fn first_application_walk(pid: u32) -> bool {
    static PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    PIDS.get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap()
        .insert(pid)
}

async fn collect_visited_into<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    deadline: tokio::time::Instant,
    progress: &mut WalkProgress<'a>,
) -> Result<bool> {
    let WalkProgress {
        visited,
        scoped_frame,
        status,
    } = progress;
    let app = match app_for_pid(conn, pid).await? {
        Some(a) => a,
        None => return Ok(false),
    };
    if first_application_walk(pid) {
        let _ = call(app.get_attributes()).await;
    }
    let zconn = conn.connection();
    let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
        .await
        .map_err(|error| anyhow!("DBus proxy unavailable: {error}"))?;

    // Seed with the app's windows in reverse order. Child cursors retain only
    // the next sibling so each subtree finishes in preorder without allocating
    // a provider's complete child list. `in_web_doc`
    // is inherited from ancestors so editables in page content can be told from
    // chrome. `frame_ordinal` is the seed's position in `get_children()` order
    // and is likewise inherited, so every node carries the identity of the
    // top-level window it belongs to.
    let seeds: Vec<RawObjectRef> = match call(app.get_children()).await {
        Some(Ok(children)) => children
            .into_iter()
            .filter_map(|child| RawObjectRef::from_atspi(&child))
            .collect(),
        _ => {
            status.incomplete("application_children_unavailable");
            Vec::new()
        }
    };

    // Resolve which seed is the caller's window before walking, from the same
    // child list the walk is about to seed from. Re-reading `get_children()`
    // later could observe a different window set, and an ordinal resolved
    // against one list but applied to another names the wrong window.
    *scoped_frame = if xid == 0 {
        None
    } else {
        resolve_window_frame(conn, pid, xid, &seeds).await
    };
    if xid != 0 && scoped_frame.is_none() {
        status.incomplete("window_scope_unresolved");
    }

    let mut stack: Vec<WalkEntry> = seeds
        .into_iter()
        .enumerate()
        .map(|(ordinal, object)| WalkEntry {
            object,
            depth: 0,
            in_web_doc: false,
            frame_ordinal: ordinal,
            children: None,
        })
        .rev()
        .collect();

    // Guard against pathological/looping trees. Defaults to 5 000 (the
    // historical hard-coded budget); callers can override via max_elements.
    let mut budget = max_elements.unwrap_or(5000usize);
    // Fast bail for an app that has stopped answering AT-SPI entirely (modal
    // grab): if several consecutive nodes each burn the full CALL_TIMEOUT, the
    // app is unresponsive and the remaining ~OP_TIMEOUT of walking would all
    // time out too. Give up after a few so type_text falls back to XTEST in a
    // few seconds rather than ~25s.
    let mut consecutive_timeouts = 0u32;
    let mut owner_cache: HashMap<String, Option<String>> = HashMap::new();

    while let Some(WalkEntry {
        object: mut oref,
        depth,
        in_web_doc: inherited_web_doc,
        frame_ordinal,
        children,
    }) = stack.pop()
    {
        if budget == 0 {
            dlog!("node budget exhausted; truncating walk");
            status.truncate("max_elements_reached");
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            dlog!("collect_visited time budget exhausted; returning partial walk");
            status.truncate("walk_deadline_reached");
            break;
        }
        budget -= 1;
        if let Some(mut children) = children {
            let index = children.next().expect("nonempty child cursor");
            let child = call(raw_child(zconn, &oref, index)).await;
            if !children.is_empty() {
                stack.push(WalkEntry {
                    object: oref,
                    depth,
                    in_web_doc: inherited_web_doc,
                    frame_ordinal,
                    children: Some(children),
                });
            }
            oref = match child {
                Some(Ok(child)) => child,
                _ => {
                    status.incomplete("children_unavailable");
                    continue;
                }
            };
        }
        // WebKitGTK publishes its embedded page on a distinct WebProcess
        // D-Bus peer and can expose blank role names for the entire subtree.
        // The peer identity is therefore the reliable document boundary when
        // role-based AT-SPI discovery cannot identify one.
        let in_web_doc = inherited_web_doc || is_web_process_bus(&oref.name);

        // accessible_for builds a proxy whose first use round-trips to the
        // target app. On a modal-grabbed (AT-SPI-unresponsive) app this is the
        // await that actually hangs, so it MUST carry the per-call timeout —
        // otherwise the loop never returns to the deadline check at the top and
        // the walk stalls past OP_TIMEOUT for callers without an outer guard
        // (snapshot bounds, insert_text). That was the residual #1936 hang.
        let acc = match call(accessible_for(conn, &oref)).await {
            Some(Ok(a)) => a,
            Some(Err(error)) => {
                dlog!("  accessible_for failed: {error:#}");
                status.incomplete("accessible_proxy_unavailable");
                continue;
            }
            None => {
                status.incomplete("accessible_proxy_timeout");
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 3 {
                    dlog!(
                        "{} consecutive AT-SPI timeouts (accessible_for); app unresponsive, bailing walk",
                        consecutive_timeouts
                    );
                    status.truncate("provider_unresponsive");
                    break;
                }
                continue;
            }
        };

        let (role_r, state_r, ifaces_r, name_r, desc_r, children_r) = tokio::join!(
            call(acc.get_role_name()),
            call(acc.get_state()),
            call(acc.get_interfaces()),
            call(acc.name()),
            call(acc.description()),
            call(acc.child_count()),
        );
        let ifaces = match ifaces_r {
            Some(Ok(i)) => {
                consecutive_timeouts = 0;
                i
            }
            // A completed-but-errored call is node-specific; keep walking.
            Some(Err(error)) => {
                dlog!("  get_interfaces failed: {error:#}");
                status.incomplete("interfaces_unavailable");
                continue;
            }
            // A timeout means the app didn't answer in CALL_TIMEOUT. A run of
            // these means the whole app is wedged — bail so callers fall back.
            None => {
                status.incomplete("interfaces_timeout");
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 3 {
                    dlog!(
                        "{} consecutive AT-SPI timeouts; app unresponsive, bailing walk",
                        consecutive_timeouts
                    );
                    status.truncate("provider_unresponsive");
                    break;
                }
                continue;
            }
        };
        if !matches!(&role_r, Some(Ok(_))) {
            status.incomplete("role_unavailable");
        }
        if !matches!(&state_r, Some(Ok(_))) {
            status.incomplete("state_unavailable");
        }
        let role = role_r.and_then(Result::ok).unwrap_or_default();
        let state_opt = state_r.as_ref().and_then(|state| state.as_ref().ok());
        // Closed native menus can expose thousands of unrealized commands.
        // Check visibility before reading sub-interfaces or children;
        // opening a menu makes its items eligible on the next observation.
        if hidden_native_menu(&role, state_opt, in_web_doc) {
            status.truncate("hidden_menu_subtrees_omitted");
            continue;
        }
        if !matches!(&name_r, Some(Ok(_))) {
            status.incomplete("name_unavailable");
        }
        if !matches!(&children_r, Some(Ok(count)) if *count >= 0) {
            status.incomplete("children_unavailable");
        }
        let has_action = ifaces.contains(Interface::Action);
        let has_editable = ifaces.contains(Interface::EditableText);
        let has_value = ifaces.contains(Interface::Value);
        let has_component = ifaces.contains(Interface::Component);
        let has_text = ifaces.contains(Interface::Text);
        let has_document = ifaces.contains(Interface::Document);

        let mut name = name_r.and_then(Result::ok).unwrap_or_default();
        if !has_editable && name.contains('\u{FFFC}') {
            name = strip_embedded_object_placeholders(&name);
        }
        let child_count = children_r
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .copied()
            .unwrap_or(0);
        let description = desc_r
            .and_then(Result::ok)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let focused = state_opt.is_some_and(|s| s.contains(State::Focused));
        let expanded = state_opt.and_then(|state| {
            if state.contains(State::Expandable) || state.contains(State::Expanded) {
                Some(state.contains(State::Expanded))
            } else {
                None
            }
        });
        let role_lower = role.to_ascii_lowercase();
        let checked = if role_lower.contains("check") {
            state_opt.map(|state| state.contains(State::Checked))
        } else {
            None
        };
        let enabled = state_opt.map(is_enabled_state);
        let selectable = state_opt.is_some_and(|state| state.contains(State::Selectable));
        let selected = if role_lower.contains("check") {
            checked
        } else if role_lower.contains("radio")
            || role_lower.contains("list item")
            || role_lower.contains("menu item")
            || matches!(role_lower.as_str(), "tab" | "page tab" | "tab item")
        {
            state_opt.map(|state| state.contains(State::Selected) || state.contains(State::Checked))
        } else {
            None
        };

        // Collect action names, numeric value/range, Text content, selective
        // Accessible attributes (`id`, `xml-roles`), and Document URL
        // concurrently in a single batch per node.
        let read_attrs = should_read_accessible_attributes(
            &role_lower,
            in_web_doc,
            has_action,
            has_editable,
            has_value,
            selectable,
        );
        let read_doc_url = is_document_role(&role) && has_document;
        let read_text = should_read_text_interface(&role_lower, has_text, has_editable, child_count);
        let need_proxies = has_action || has_value || read_text || read_doc_url;

        let attrs_fut = async {
            if read_attrs {
                call(acc.get_attributes()).await.and_then(Result::ok)
            } else {
                None
            }
        };
        let sub_ifaces_fut = async {
            if !need_proxies {
                return Ok((Vec::new(), None, None, None, None, None, false));
            }
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                return Err(());
            };
            let action_fut = async {
                if !has_action {
                    return Vec::new();
                }
                if let Some(Ok(ap)) = call(proxies.action()).await {
                    read_action_names(&ap).await
                } else {
                    Vec::new()
                }
            };
            let value_fut = async {
                if !has_value {
                    return (None, None, None);
                }
                if let Some(Ok(vp)) = call(proxies.value()).await {
                    let (cur_r, min_r, max_r) = tokio::join!(
                        call(vp.current_value()),
                        call(vp.minimum_value()),
                        call(vp.maximum_value()),
                    );
                    let cur = cur_r.and_then(Result::ok).map(format_value);
                    let min_v = min_r.and_then(Result::ok).filter(|v| v.is_finite());
                    let max_v = max_r.and_then(Result::ok).filter(|v| v.is_finite());
                    (cur, min_v, max_v)
                } else {
                    (None, None, None)
                }
            };
            let text_fut = async {
                if !read_text {
                    return (None, false);
                }
                let mut text_content = None;
                if let Some(Ok(tp)) = call(proxies.text()).await {
                    let count = call(tp.character_count()).await.and_then(Result::ok);
                    if let Some(count) = count {
                        text_content = if count == 0 {
                            Some(String::new())
                        } else {
                            call(tp.get_text(0, count.min(4096)))
                                .await
                                .and_then(Result::ok)
                        };
                    }
                }
                let missing = text_content.is_none();
                (text_content, missing)
            };
            let doc_fut = async {
                if !read_doc_url {
                    return None;
                }
                let doc = call(proxies.document()).await?.ok()?;
                let attrs = call(doc.get_attributes()).await?.ok()?;
                attrs
                    .get("DocURL")
                    .or_else(|| attrs.get("URI"))
                    .or_else(|| attrs.get("docurl"))
                    .or_else(|| attrs.get("uri"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            };
            let (actions, (val, min_v, max_v), (text_content, text_missing), doc_url) =
                tokio::join!(action_fut, value_fut, text_fut, doc_fut);
            Ok((
                actions,
                val,
                min_v,
                max_v,
                text_content,
                doc_url,
                text_missing,
            ))
        };

        let (attrs_opt, sub_res) = tokio::join!(attrs_fut, sub_ifaces_fut);
        let accessible_id = attrs_opt
            .as_ref()
            .and_then(|m| m.get("id"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let aria_role = attrs_opt
            .as_ref()
            .and_then(|m| m.get("xml-roles"))
            .and_then(|s| s.split_whitespace().next())
            .map(str::to_owned)
            .filter(|s| !s.is_empty());

        let (actions, mut value, min_value, max_value, text_content, url) = match sub_res {
            Ok((actions, val, min_v, max_v, text_content, doc_url, text_missing)) => {
                if text_missing {
                    status.incomplete("text_unavailable");
                }
                (actions, val, min_v, max_v, text_content, doc_url)
            }
            Err(()) => {
                status.incomplete("interface_proxies_unavailable");
                (Vec::new(), None, None, None, None, None)
            }
        };

        if let Some(text) = text_content {
            // Keep editable contents separate from their accessible label so
            // edits (including clearing the field) remain observable.
            if has_editable && !has_value {
                value = Some(text);
            } else {
                let cleaned = strip_embedded_object_placeholders(&text);
                if !cleaned.is_empty() {
                    if name.trim().is_empty() {
                        name = cleaned;
                    } else if value.is_none() && !same_non_whitespace_text(&cleaned, &name) {
                        value = Some(cleaned);
                    }
                }
            }
        }

        // Children inherit web-document context, plus this node's own role.
        let child_in_web_doc = in_web_doc || is_document_role(&role);

        // Batch child discovery with single-RT `GetChildren` for non-managed
        // containers with <= 512 children; keep incremental `GetChildAtIndex`
        // cursors for larger containers (and omit `ManagesDescendants` virtual
        // trees such as spreadsheets that expose millions of virtual cells).
        if let Some(Ok(count)) = children_r {
            if count > 0 {
                if state_opt.is_none() {
                    // Without state, virtual-child ownership is unknown.
                    status.incomplete("state_unavailable");
                } else if state_opt.is_some_and(|state| state.contains(State::ManagesDescendants)) {
                    status.truncate("managed_descendants_omitted");
                } else if max_depth.is_some_and(|limit| depth >= limit) {
                    status.truncate("max_depth_reached");
                } else if budget == 0 {
                    status.truncate("max_elements_reached");
                } else if count <= GET_CHILDREN_BATCH_LIMIT {
                    match call(raw_children(zconn, &oref)).await {
                        Some(Ok(kids)) if !kids.is_empty() => {
                            for kid in kids.into_iter().rev() {
                                stack.push(WalkEntry {
                                    object: kid,
                                    depth: depth + 1,
                                    in_web_doc: child_in_web_doc,
                                    frame_ordinal,
                                    children: None,
                                });
                            }
                        }
                        _ => {
                            // Fallback to incremental GetChildAtIndex cursor if
                            // a bridge rejects GetChildren.
                            stack.push(WalkEntry {
                                object: oref.clone(),
                                depth: depth + 1,
                                in_web_doc: child_in_web_doc,
                                frame_ordinal,
                                children: Some(0..count),
                            });
                        }
                    }
                } else {
                    stack.push(WalkEntry {
                        object: oref.clone(),
                        depth: depth + 1,
                        in_web_doc: child_in_web_doc,
                        frame_ordinal,
                        children: Some(0..count),
                    });
                }
            }
        }

        let unique_owner = match owner_cache.get(&oref.name) {
            Some(owner) => owner.clone(),
            None => {
                let owner = canonical_unique_owner(&dbus, &oref.name).await;
                owner_cache.insert(oref.name.clone(), owner.clone());
                owner
            }
        };
        if unique_owner.is_none() {
            status.incomplete("unique_owner_unavailable");
        }
        let identity = unique_owner.map(|unique_owner| AtspiIdentity {
            unique_owner,
            object_path: oref.path.clone(),
        });

        visited.push(Visited {
            depth,
            role,
            name,
            description,
            value,
            checked,
            enabled,
            selected,
            expanded,
            selectable,
            accessible_id,
            aria_role,
            url,
            min_value,
            max_value,
            actions,
            has_editable,
            has_value,
            has_component,
            focused,
            in_web_doc,
            frame_ordinal,
            identity,
            acc,
        });
    }

    Ok(true)
}

/// Render visited nodes into the markdown + node list `walk_tree` returns.
/// Format matches the historical pyatspi output exactly so downstream parsing
/// (`extract_text_from_markdown`, `query_dom`) is unaffected.
///
/// `parent_at_depth` tracks the most recently emitted actionable index at
/// each depth, so descendants can look up their parent_element_index without
/// a second pass.
///
/// `only_frame` restricts what is *emitted* to one application top-level while
/// leaving the index space application-wide. Element indices are the contract
/// between a snapshot and every actuator that later takes one
/// (`perform_action`, `focus_element`, `set_value`, …), and those resolve an
/// index against the whole application. Renumbering per window would make a
/// window-scoped snapshot's indices name different elements at actuation time.
fn render(visited: &[Visited<'_>], only_frame: Option<usize>) -> (String, Vec<AtspiNode>) {
    let mut md = String::new();
    let mut nodes = Vec::new();
    let mut idx = 0usize;
    let mut current_frame: Option<usize> = None;
    // Sparse stack: parent_at_depth[d] = Some(idx) for the actionable node
    // most recently emitted at depth d. When a new node appears at depth d,
    // its parent_element_index is the closest ancestor at depth < d that has
    // an entry. We invalidate deeper entries on each emit so stale siblings
    // don't leak across subtrees.
    let mut parent_at_depth: Vec<Option<usize>> = Vec::new();

    for v in visited {
        // Ancestry never spans two top-levels, so a frame change retires every
        // recorded parent. Without this a window's first descendants could
        // inherit a parent index from the previous window's subtree.
        if current_frame != Some(v.frame_ordinal) {
            current_frame = Some(v.frame_ordinal);
            parent_at_depth.clear();
        }
        let emit = only_frame.is_none_or(|frame| frame == v.frame_ordinal);
        let indent = "  ".repeat(v.depth);
        // Resolve parent: walk parent_at_depth from v.depth-1 down to 0.
        let parent_element_index = if v.depth == 0 {
            None
        } else {
            (0..v.depth)
                .rev()
                .find_map(|d| parent_at_depth.get(d).copied().flatten())
        };

        let element_index = is_indexable(v).then_some(idx);
        if emit {
            nodes.push(AtspiNode {
                element_index,
                role: v.role.clone(),
                name: (!v.name.is_empty()).then(|| v.name.clone()),
                value: v.value.clone(),
                checked: v.checked,
                enabled: v.enabled,
                selected: v.selected,
                focused: Some(v.focused),
                description: v.description.clone(),
                actions: v.actions.clone(),
                element_key: element_index.unwrap_or_default() as u64,
                depth: v.depth,
                parent_element_index,
                in_web_content: v.in_web_doc,
                identity: v.identity.clone(),
                expanded: v.expanded,
                accessible_id: v.accessible_id.clone(),
                aria_role: v.aria_role.clone(),
                url: v.url.clone(),
                min_value: v.min_value,
                max_value: v.max_value,
            });
        }
        if is_indexable(v) {
            if !emit {
                // Consume the index without emitting: indices stay aligned with
                // the application-wide walk the actuators perform.
                idx += 1;
                continue;
            }
            let act_str = v.actions.join(",");
            let val_part = match &v.value {
                Some(val) if !val.is_empty() => format!(" value=\"{val}\""),
                _ => String::new(),
            };
            md.push_str(&format!(
                "{indent}- [{idx}] {role} \"{name}\"{val_part} [actions=[{act_str}]]\n",
                role = v.role,
                name = v.name,
            ));
            // Record this actionable index at its depth, and invalidate any
            // deeper entries from a previous subtree.
            while parent_at_depth.len() <= v.depth {
                parent_at_depth.push(None);
            }
            parent_at_depth[v.depth] = Some(idx);
            for deeper in (v.depth + 1)..parent_at_depth.len() {
                parent_at_depth[deeper] = None;
            }
            idx += 1;
        } else if emit && !v.name.is_empty() {
            md.push_str(&format!(
                "{indent}- {role} = \"{name}\"\n",
                role = v.role,
                name = v.name,
            ));
        }
    }

    (md, nodes)
}

/// Format an AT-SPI numeric value like the historical `str(currentValue)`
/// (e.g. `1.0`), so `value="..."` fields stay byte-compatible.
fn format_value(v: f64) -> String {
    format!("{v:?}")
}

/// Interpret the positive AT-SPI states that establish user operability.
///
/// GTK3 commonly publishes both `Enabled` and `Sensitive`. GTK4's native
/// exporter derives widget operability from its `disabled` accessibility state
/// and publishes `Sensitive` alone for an enabled widget. Either positive state
/// therefore establishes operability; an empty set still means disabled.
fn is_enabled_state(state: &StateSet) -> bool {
    state.contains(State::Enabled) || state.contains(State::Sensitive)
}

/// Whether a walked node is exposed as an indexed, usable element.
///
/// Historically this was "the node advertises AT-SPI Actions" (buttons, menu
/// items, links). That silently dropped Value-only widgets, editable text, and
/// selectable list rows. GTK list rows expose Component + Selectable state but
/// no Action even though a coordinate click on their bounds is operable. Keep
/// every such control in the shared index space so physical-input fallbacks can
/// address it without inventing pixels in the caller. Some GTK4 buttons expose
/// only Component plus their control role; include those only when the state set
/// positively verifies that they are enabled. Passive component-backed labels
/// and containers remain outside the index.
///
/// This predicate is the single source of truth for the element-index space and
/// MUST be applied identically in `render` and in every `action_nodes` filter
/// (`perform_action`, `set_value`, `get_element_bounds`, snapshot bounds);
/// any divergence would desync indices between the snapshot and the operations.
fn is_indexable(v: &Visited) -> bool {
    is_indexable_capabilities(
        &v.role,
        !v.actions.is_empty(),
        v.has_editable,
        v.has_value,
        v.selectable,
        v.has_component,
        v.enabled,
    )
}

fn select_indexable_target<'v, 'a>(
    visited: &'v [Visited<'a>],
    idx: usize,
    identity: Option<&AtspiIdentity>,
) -> Result<&'v Visited<'a>> {
    select_indexable_target_in_frame(visited, idx, identity, None)
}

fn select_indexable_target_in_frame<'v, 'a>(
    visited: &'v [Visited<'a>],
    idx: usize,
    identity: Option<&AtspiIdentity>,
    only_frame: Option<usize>,
) -> Result<&'v Visited<'a>> {
    if let Some(identity) = identity {
        let mut matches = visited.iter().filter(|node| {
            is_indexable(node)
                && node.identity.as_ref() == Some(identity)
                && only_frame.is_none_or(|frame| node.frame_ordinal == frame)
        });
        let target = matches.next().ok_or_else(|| {
            anyhow!(
                "stale AT-SPI identity {}{}: owner disappeared or object was removed",
                identity.unique_owner,
                identity.object_path
            )
        })?;
        if matches.next().is_some() {
            return Err(anyhow!(
                "ambiguous AT-SPI identity {}{}",
                identity.unique_owner,
                identity.object_path
            ));
        }
        return Ok(target);
    }
    let action_nodes = visited
        .iter()
        .filter(|node| is_indexable(node))
        .collect::<Vec<_>>();
    action_nodes
        .get(idx)
        .copied()
        .ok_or_else(|| anyhow!("element {idx} not found (total: {})", action_nodes.len()))
}

fn is_indexable_capabilities(
    role: &str,
    has_action: bool,
    has_editable: bool,
    has_value: bool,
    has_selectable_state: bool,
    has_component: bool,
    enabled: Option<bool>,
) -> bool {
    let normalized_role = role.trim().to_ascii_lowercase();
    let pixel_addressable_control = has_component
        && enabled == Some(true)
        && matches!(normalized_role.as_str(), "button" | "push button");
    !is_passive_role(&normalized_role)
        && (has_action
            || has_editable
            || has_value
            || has_selectable_state
            || pixel_addressable_control)
        && enabled == Some(true)
}

// ── Public (sync) entry points ───────────────────────────────────────────────

pub fn walk_tree(pid: u32) -> Result<Option<(String, Vec<AtspiNode>)>> {
    walk_tree_bounded(pid, 0, None, None)
        .map(|snapshot| snapshot.map(|walked| (walked.markdown, walked.nodes)))
}

/// One accessibility snapshot, plus whether it was provably narrowed to the
/// caller's window.
pub struct WalkedTree {
    pub markdown: String,
    pub nodes: Vec<AtspiNode>,
    pub bounds: Vec<(usize, i32, i32, u32, u32)>,
    /// True when a non-zero `xid` was resolved to exactly one application
    /// top-level and the snapshot contains only that window's nodes. False
    /// means the snapshot spans every window the application publishes.
    pub window_scoped: bool,
    pub complete: bool,
    pub truncated: bool,
    pub incomplete_notes: Vec<String>,
}

/// Walk the AT-SPI tree with caller-supplied node + depth caps.
/// `max_elements = None` keeps the 5 000-node default; `max_depth = None`
/// keeps unbounded depth. Defaults to the 5 000 ms [`OBSERVATION_WALK_BUDGET`].
pub fn walk_tree_bounded(
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> Result<Option<WalkedTree>> {
    walk_tree_bounded_with_timeout(
        pid,
        xid,
        max_elements,
        max_depth,
        OBSERVATION_WALK_BUDGET,
    )
}

pub(super) fn walk_tree_bounded_with_timeout(
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: Duration,
) -> Result<Option<WalkedTree>> {
    walk_tree_bounded_with_options(pid, xid, max_elements, max_depth, timeout, true)
}

pub(super) fn walk_tree_bounded_with_options(
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: Duration,
    include_bounds: bool,
) -> Result<Option<WalkedTree>> {
    runtime().block_on(async {
        // Tree traversal and bounds collection form one snapshot. Keep one
        // deadline for both phases so a dead AT-SPI peer cannot outlive the
        // operation timeout while resolving geometry.
        let deadline = tokio::time::Instant::now() + timeout;
        for attempt in 0..2 {
            let conn = match before_snapshot_deadline(deadline, shared_connection()).await {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    if attempt == 0 && reset_connection_if_transport_error(&err).await {
                        continue;
                    }
                    return Err(err);
                }
                Err(_) => return Ok(None),
            };
            let walked = match collect_visited_until(
                &conn,
                pid,
                xid,
                max_elements,
                max_depth,
                deadline,
            )
            .await
            {
                Ok(walked) => walked,
                Err(err) => {
                    if attempt == 0 && reset_connection_if_transport_error(&err).await {
                        continue;
                    }
                    return Err(err);
                }
            };
            let Some((visited, scoped_frame, mut status)) = walked else {
                return Ok(None);
            };
            let (markdown, nodes) = render(&visited, scoped_frame);
            let bounds = if include_bounds {
                let mut bounds = Vec::new();
                if !matches!(
                    before_snapshot_deadline(
                        deadline,
                        element_bounds_for_visited(&visited, pid, xid, deadline, &mut bounds),
                    )
                    .await,
                    Ok(true)
                ) {
                    dlog!("element bounds timed out for pid {pid}");
                    status.incomplete("element_bounds_timeout");
                }
                // Bounds are keyed by the application-wide element index, so drop
                // entries for windows this snapshot no longer shows.
                if scoped_frame.is_some() {
                    let emitted: std::collections::HashSet<usize> =
                        nodes.iter().filter_map(|node| node.element_index).collect();
                    bounds
                        .into_iter()
                        .filter(|(index, ..)| emitted.contains(index))
                        .collect()
                } else {
                    bounds
                }
            } else {
                Vec::new()
            };
            return Ok(Some(WalkedTree {
                markdown,
                nodes,
                bounds,
                window_scoped: scoped_frame.is_some(),
                complete: status.complete,
                truncated: status.truncated,
                incomplete_notes: status.incomplete_notes,
            }));
        }
        Ok(None)
    })
}

/// Bounded window-scoped live walk to recover a stale `AtspiIdentity` by its
/// structural [`ElementRefetchSignature`]. Succeeds ONLY when `ctx.unique_signature`
/// carries a non-empty anchor (already verified unique in the cached snapshot)
/// AND matches **exactly one** live node in the target window.
async fn refetch_identity_by_signature(
    conn: &AccessibilityConnection,
    pid: u32,
    ctx: &RefetchContext,
    deadline: tokio::time::Instant,
) -> Result<Option<AtspiIdentity>> {
    let Some(target_sig) = ctx
        .unique_signature
        .as_ref()
        .filter(|sig| sig.has_identifying_anchor())
    else {
        return Ok(None);
    };
    let Some((visited, scoped_frame, _)) =
        collect_visited_until(conn, pid, ctx.xid, None, None, deadline).await?
    else {
        return Ok(None);
    };
    if ctx.xid != 0 && scoped_frame.is_none() {
        return Ok(None);
    }
    let mut matched: Option<AtspiIdentity> = None;
    for node in &visited {
        if let Some(frame) = scoped_frame {
            if node.frame_ordinal != frame {
                continue;
            }
        }
        let cand_sig = ElementRefetchSignature::from_parts(
            &node.role,
            &node.name,
            node.accessible_id.as_deref(),
            node.description.as_deref(),
        );
        if &cand_sig == target_sig {
            if matched.is_some() {
                // Ambiguous in live window -> fail closed.
                return Ok(None);
            }
            matched = node.identity.clone();
            if matched.is_none() {
                return Ok(None);
            }
        }
    }
    Ok(matched)
}

/// Synchronous wrapper for bounded dual-unique stale-element refetch.
pub fn refetch_stale_element(
    pid: u32,
    xid: u64,
    unique_signature: &ElementRefetchSignature,
) -> Result<Option<AtspiIdentity>> {
    if !unique_signature.has_identifying_anchor() {
        return Ok(None);
    }
    let ctx = RefetchContext {
        xid,
        unique_signature: Some(unique_signature.clone()),
    };
    bounded(
        async move {
            let conn = shared_connection().await?;
            let deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
            refetch_identity_by_signature(&conn, pid, &ctx, deadline).await
        },
        || Ok(None),
    )
}

/// Pick the editable node to write into, by priority:
///   1. the focused editable (if the toolkit exposes focus),
///   2. an editable inside web/document content — for a browser this is the
///      page's field, not the address bar (which sorts first in the tree but is
///      chrome),
///   3. the first editable anywhere (covers single-field apps like a GTK dialog
///      entry, or a GTK4 GtkEntry).
fn pick_editable<'v, 'a>(visited: &'v [Visited<'a>]) -> Option<&'v Visited<'a>> {
    visited
        .iter()
        .find(|v| v.has_editable && v.focused)
        .or_else(|| visited.iter().find(|v| v.has_editable && v.in_web_doc))
        .or_else(|| visited.iter().find(|v| v.has_editable))
}

/// Try to write `text` into the best editable node in `visited` via AT-SPI
/// EditableText. Returns `Ok(true)` if the write was acknowledged,
/// `Ok(false)` if no editable was found.
async fn write_into_editable(
    visited: &[Visited<'_>],
    text: &str,
    attempt: &InputAttempt,
) -> Result<bool> {
    let target = match pick_editable(visited) {
        Some(t) => t,
        None => return Ok(false),
    };
    write_into_editable_target(target, text, attempt).await
}

async fn write_into_editable_target(
    target: &Visited<'_>,
    text: &str,
    attempt: &InputAttempt,
) -> Result<bool> {
    dlog!(
        "insert target: role={:?} in_web_doc={} focused={} has_component={}",
        target.role,
        target.in_web_doc,
        target.focused,
        target.has_component
    );

    let proxies = target
        .acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;

    write_through_editable_proxies(&proxies, text, attempt).await
}

async fn write_through_editable_proxies(
    proxies: &atspi::proxy::proxy_ext::Proxies<'_>,
    text: &str,
    attempt: &InputAttempt,
) -> Result<bool> {
    let et = proxies
        .editable_text()
        .await
        .map_err(|e| anyhow!("EditableText unavailable: {e}"))?;

    let off = proxies.text().await?.caret_offset().await?;
    let len = i32::try_from(text.len())
        .map_err(|_| anyhow!("AT-SPI text exceeds the supported UTF-8 byte length"))?;

    attempt.dispatch();
    if !et.insert_text(off, text, len).await? {
        return Err(anyhow!("AT-SPI InsertText returned false"));
    }
    Ok(true)
}

/// Run `op` against a direct `AccessibleProxy` for `identity`. If `op` fails
/// with a stale AT-SPI error (`UnknownObject` / `UnknownInterface` /
/// `ServiceUnknown` / `StaleAtspiElement`) and `refetch` carries a unique
/// signature anchor, perform a bounded dual-unique refetch walk and retry `op`
/// once against the refreshed `AtspiIdentity`.
async fn with_direct_identity_or_refetch<T, F, Fut>(
    conn: &AccessibilityConnection,
    pid: u32,
    identity: &AtspiIdentity,
    refetch: Option<&RefetchContext>,
    refetch_deadline: tokio::time::Instant,
    mut op: F,
) -> Result<T>
where
    F: FnMut(AtspiIdentity) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    match op(identity.clone()).await {
        Ok(value) => Ok(value),
        Err(err) => {
            if reset_connection_if_transport_error(&err).await {
                return Err(err);
            }
            if is_stale_atspi_error(&err) {
                if let Some(ctx) = refetch {
                    if let Some(refreshed) =
                        refetch_identity_by_signature(conn, pid, ctx, refetch_deadline).await?
                    {
                        return op(refreshed).await;
                    }
                }
                if err.downcast_ref::<StaleAtspiElement>().is_some() {
                    return Err(err);
                }
                return Err(StaleAtspiElement(format!(
                    "stale AT-SPI element {}{}: {err}",
                    identity.unique_owner, identity.object_path
                ))
                .into());
            }
            Err(err)
        }
    }
}

/// Write into the best editable exposed by the current AT-SPI tree without
/// falling through to synthetic X11 input.
pub fn type_into_editable(pid: u32, text: &str) -> Result<()> {
    let attempt = InputAttempt::default();
    attempt.finish(bounded(
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            if write_into_editable(&visited, text, &attempt).await? {
                Ok(())
            } else {
                Err(anyhow!("no writable AT-SPI element found for pid {pid}"))
            }
        },
        || Err(anyhow!("AT-SPI editable lookup timed out for pid {pid}")),
    ))
}

/// Insert only into the focused editable of the resolved window. Never search a sibling window.
pub fn type_into_focused_window(pid: u32, xid: u64, text: &str) -> Result<()> {
    let attempt = InputAttempt::default();
    attempt.finish(bounded(
        async {
            let conn = shared_connection().await?;
            let (visited, frame, _) = collect_visited_bounded(&conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application"))?;
            let frame = frame.ok_or_else(|| anyhow!("window has no exact AT-SPI frame"))?;
            let target = visited
                .iter()
                .find(|node| node.frame_ordinal == frame && node.focused && node.has_editable)
                .ok_or_else(|| anyhow!("no focused editable in the selected window"))?;
            if write_into_editable_target(target, text, &attempt).await? {
                Ok(())
            } else {
                Err(anyhow!("focused element does not support insertion"))
            }
        },
        || Err(anyhow!("focused window insertion timed out")),
    ))
}

async fn write_into_direct_identity(
    conn: &AccessibilityConnection,
    pid: u32,
    idx: usize,
    identity: &AtspiIdentity,
    text: &str,
    attempt: &InputAttempt,
) -> Result<()> {
    let acc = direct_accessible_for(conn, pid, identity).await?;
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| classify_zbus_error("interface proxies unavailable", identity, e))?;
    let et = proxies
        .editable_text()
        .await
        .map_err(|e| classify_zbus_error("EditableText unavailable", identity, e))?;
    let text_proxy = proxies
        .text()
        .await
        .map_err(|e| classify_zbus_error("Text unavailable", identity, e))?;
    let off = text_proxy
        .caret_offset()
        .await
        .map_err(|e| classify_zbus_error("caret_offset failed", identity, e))?;
    let len = i32::try_from(text.len())
        .map_err(|_| anyhow!("AT-SPI text exceeds the supported UTF-8 byte length"))?;

    attempt.dispatch();
    let inserted = et
        .insert_text(off, text, len)
        .await
        .map_err(|e| classify_zbus_error("InsertText failed", identity, e))?;
    if !inserted {
        return Err(anyhow!(
            "element {idx} rejected AT-SPI InsertText (returned false)"
        ));
    }
    Ok(())
}

/// Write into the exact indexed editable exposed by the caller's snapshot.
pub fn type_into_editable_at(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    text: &str,
) -> Result<()> {
    type_into_editable_at_with_refetch(pid, idx, identity, None, text)
}

pub fn type_into_editable_at_with_refetch(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
    text: &str,
) -> Result<()> {
    let attempt = InputAttempt::default();
    attempt.finish(bounded(
        async {
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        let attempt = &attempt;
                        async move {
                            write_into_direct_identity(&conn, pid, idx, &id, text, attempt).await
                        }
                    },
                )
                .await;
            }
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = select_indexable_target(&visited, idx, None)?;
            if write_into_editable_target(target, text, &attempt).await? {
                Ok(())
            } else {
                Err(anyhow!(
                    "element {idx} is not writable through AT-SPI EditableText"
                ))
            }
        },
        || {
            Err(anyhow!(
                "AT-SPI editable write timed out for element {idx} in pid {pid}"
            ))
        },
    ))
}

pub fn insert_text(pid: u32, text: &str) -> Result<bool> {
    let attempt = InputAttempt::default();
    attempt.finish(bounded(
        async {
            let conn = shared_connection().await?;
            let visited = match collect_visited(&conn, pid).await? {
                Some(v) => v,
                None => return Ok(false),
            };

            dlog!(
                "insert_text: {} node(s), {} editable, {} entry/text-role",
                visited.len(),
                visited.iter().filter(|v| v.has_editable).count(),
                visited
                    .iter()
                    .filter(|v| v.role.contains("entry") || v.role.contains("text"))
                    .count(),
            );

            if write_into_editable(&visited, text, &attempt).await? {
                return Ok(true);
            }

            // GTK3 fallback: the toolkit exposes entry/text nodes in the tree (so
            // get_text reads work) but gates EditableText on focus/activation. Try
            // finding an entry/text role with Component bounds and use X11 click+type.
            dlog!("AT-SPI EditableText unavailable; checking for entry/text with Component for X11 fallback");

            let entry_candidate = visited.iter().find(|v| {
                let r = v.role.to_ascii_lowercase();
                (r.contains("entry") || r.contains("text")) && v.has_component
            });

            if let Some(entry) = entry_candidate {
                dlog!(
                "GTK3 fallback: found entry role={:?} with Component; attempting X11 click+type",
                entry.role
            );

                // Get the entry widget's screen bounds via Component.GetExtents.
                if let Ok(proxies) = entry.acc.proxies().await {
                    if let Ok(comp) = proxies.component().await {
                        if let Some(Ok((x, y, w, h))) =
                            call(comp.get_extents(CoordType::Screen)).await
                        {
                            // Click the center of the entry to establish widget focus (not window focus).
                            let cx = x + (w.max(0) / 2);
                            let cy = y + (h.max(0) / 2);
                            dlog!("GTK3 fallback: entry bounds ({x},{y} {w}x{h}), clicking center ({cx},{cy})");

                            // Get the window XID for this app so we can send X11 events to it.
                            let Some(xid) = entry_find_window_xid(pid).await else {
                                dlog!("GTK3 fallback: could not find window XID");
                                return Ok(false);
                            };

                            // Translate screen coords to window-local coords for XSendEvent.
                            let Some((wx, wy)) = screen_to_window_coords(xid, cx, cy) else {
                                dlog!("GTK3 fallback: screen-to-window coord translation failed");
                                return Ok(false);
                            };

                            dlog!("GTK3 fallback: window XID {xid}, local coords ({wx},{wy})");

                            // Click the entry to focus the widget (widget focus, not window focus).
                            attempt.dispatch();
                            crate::input::send_click(xid as u64, wx, wy, 1, 1)?;

                            // Small delay for the click to register and the widget to update focus.
                            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

                            // Now type via X11 XSendEvent — the entry widget has internal focus
                            // so it should accept the keystrokes even though the window is unfocused.
                            crate::input::send_type_text(xid as u64, text)?;

                            dlog!("GTK3 fallback: X11 click+type succeeded");
                            return Ok(true);
                        }
                    }
                }
            }

            Ok(false)
        },
        || Err(anyhow!("AT-SPI insert_text timed out for pid {pid}")),
    ))
}

/// Classify what holds keyboard focus in `pid`'s tree, so `type_text` can target
/// the thing the user just clicked rather than the first editable anywhere:
///   `Some(true)`  — a focused **editable** widget (a text entry/box). AT-SPI
///                   EditableText insertion targets it correctly.
///   `Some(false)` — a focused **non-editable** widget that still accepts typed
///                   input (a spreadsheet cell/grid, a terminal, a canvas). An
///                   AT-SPI editable search would grab the wrong field here (e.g.
///                   gnumeric's name box), so the caller should synth-type into
///                   the focused widget instead.
///   `None`        — nothing is focused (or the app is unreachable): fall back to
///                   the focus-free "first editable" path for background typing.
pub fn focused_is_editable(pid: u32) -> Result<Option<bool>> {
    bounded(
        async {
            let conn = shared_connection().await?;
            let visited = match collect_visited(&conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            Ok(visited.iter().find(|v| v.focused).map(|v| v.has_editable))
        },
        || Ok(None),
    )
}

/// Find the window XID for a PID by listing its X11 windows.
async fn entry_find_window_xid(pid: u32) -> Option<u64> {
    use crate::x11::list_windows;

    // List X11 windows for that PID and return the first one.
    let windows = list_windows(Some(pid));
    let xid = windows.first()?.xid;
    Some(xid)
}

/// Translate screen coordinates to window-local coordinates.
fn screen_to_window_coords(xid: u64, screen_x: i32, screen_y: i32) -> Option<(i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let window = xid as u32;

    // Get window geometry to find its screen position.
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;

    // Translate to root coordinates (screen coords of window's origin).
    let trans = conn
        .translate_coordinates(window, geom.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;

    // Window-local = screen - window_origin.
    Some((screen_x - trans.dst_x as i32, screen_y - trans.dst_y as i32))
}

/// Activation verbs an AT-SPI action name may carry. Compared against the
/// segment after the last `.`, because GTK4 exposes namespaced action names
/// (`buffer.delete-line`, `clipboard.copy`) while GTK3/Qt expose bare ones
/// (`click`, `activate`).
const ACTIVATION_VERBS: &[&str] = &[
    "click",
    // Chromium exposes this on a static/text node whose clickable target is an
    // ancestor. Dropping it would take away a working path.
    "clickancestor",
    "activate",
    "press",
    "invoke",
    "toggle",
    "open",
    "jump",
    "dodefault",
];

/// Checkbox-only verbs exposed by Chromium's AT-SPI bridge. These are not
/// globally safe activation names: an unrelated widget may advertise a
/// namespaced action ending in `check`, so the role gate is mandatory.
const CHECKBOX_ACTIVATION_VERBS: &[&str] = &["check", "uncheck"];

fn normalized_action_verb(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or(name)
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Is this action name an activation — the AT-SPI analogue of a click?
///
/// Position is not meaning. A GTK4 text view advertises fifteen actions whose
/// first is `buffer.delete-line`, so actuating "action 0" there deletes a line
/// of the user's document instead of placing a caret.
fn is_activation_action(name: &str) -> bool {
    let verb = normalized_action_verb(name);
    ACTIVATION_VERBS.contains(&verb.as_str())
}

fn is_checkbox_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box" | "checkbox" | "radio button" | "toggle button" | "switch"
            | "check menu item" | "radio menu item"
    )
}

/// Index of the action to actuate, or `None` when the element advertises no
/// activation. `None` must not fall back to index 0: firing an arbitrary
/// action is worse than reporting that there is nothing to fire.
pub(super) fn activation_index(role: &str, actions: &[String]) -> Option<usize> {
    actions.iter().position(|action| {
        is_activation_action(action)
            || (is_checkbox_role(role)
                && CHECKBOX_ACTIVATION_VERBS.contains(&normalized_action_verb(action).as_str()))
    })
}

fn is_menu_role(role: &str) -> bool {
    role.trim().to_ascii_lowercase().contains("menu")
}

/// Find one exact visible menu lineage in a flattened pre-order AT-SPI walk.
/// Unlabelled menu containers are transparent; all labelled menu ancestors
/// must match the requested prefix, so duplicate labels elsewhere fail closed.
fn exact_menu_path_matches(visited: &[Visited<'_>], path: &[String]) -> Vec<usize> {
    let mut parent_at_depth: Vec<Option<usize>> = Vec::new();
    let mut parents = vec![None; visited.len()];
    for (index, node) in visited.iter().enumerate() {
        parents[index] = if node.depth == 0 {
            None
        } else {
            (0..node.depth)
                .rev()
                .find_map(|depth| parent_at_depth.get(depth).copied().flatten())
        };
        while parent_at_depth.len() <= node.depth {
            parent_at_depth.push(None);
        }
        parent_at_depth[node.depth] = Some(index);
        for deeper in (node.depth + 1)..parent_at_depth.len() {
            parent_at_depth[deeper] = None;
        }
    }

    visited
        .iter()
        .enumerate()
        .filter_map(|(index, node)| {
            if !is_menu_role(&node.role)
                || node.enabled == Some(false)
                || node.name.trim() != path.last().map(String::as_str).unwrap_or("")
            {
                return None;
            }
            let mut lineage = Vec::new();
            let mut cursor = Some(index);
            while let Some(current) = cursor {
                let ancestor = &visited[current];
                if is_menu_role(&ancestor.role) && !ancestor.name.trim().is_empty() {
                    lineage.push(ancestor.name.trim());
                }
                cursor = parents[current];
            }
            lineage.reverse();
            lineage.dedup();
            (lineage == path.iter().map(String::as_str).collect::<Vec<_>>()).then_some(index)
        })
        .collect()
}

/// Resolve and invoke an application menu one live hierarchy level at a time.
/// Every hop re-walks AT-SPI after the preceding menu has materialized; no
/// snapshot index is retained across mutations.
pub fn invoke_menu_path(pid: u32, path: &[String]) -> Result<()> {
    bounded(
        async {
            let conn = shared_connection().await?;
            for depth in 0..path.len() {
                let visited = collect_visited(&conn, pid)
                    .await?
                    .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
                let matches = exact_menu_path_matches(&visited, &path[..=depth]);
                let target_index = match matches.as_slice() {
                    [index] => *index,
                    [] => anyhow::bail!("menu path segment {depth} was not found"),
                    _ => anyhow::bail!("menu path segment {depth} is ambiguous"),
                };
                let target = &visited[target_index];
                if target.enabled == Some(false) {
                    anyhow::bail!("menu path segment {depth} is disabled");
                }
                let chosen = activation_index(&target.role, &target.actions).ok_or_else(|| {
                    anyhow!("menu path segment {depth} has no safe activation action")
                })?;
                let proxies = target
                    .acc
                    .proxies()
                    .await
                    .map_err(|error| anyhow!("interface proxies unavailable: {error}"))?;
                let action = proxies
                    .action()
                    .await
                    .map_err(|error| anyhow!("Action unavailable: {error}"))?;
                let accepted = action
                    .do_action(chosen as i32)
                    .await
                    .map_err(|error| anyhow!("doAction failed: {error}"))?;
                if !accepted {
                    anyhow::bail!("menu path segment {depth} rejected its native action");
                }
                if depth + 1 != path.len() {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
            Ok(())
        },
        || Err(anyhow!("invoke_menu timed out for pid {pid}")),
    )
}

async fn perform_action_direct(
    conn: &AccessibilityConnection,
    pid: u32,
    idx: usize,
    identity: &AtspiIdentity,
    attempt: &InputAttempt,
) -> Result<(String, bool)> {
    let acc = direct_accessible_for(conn, pid, identity).await?;
    let (role_r, state_r, ifaces_r) = tokio::join!(
        call(acc.get_role_name()),
        call(acc.get_state()),
        call(acc.get_interfaces()),
    );
    let ifaces = match ifaces_r {
        Some(Ok(ifaces)) => ifaces,
        Some(Err(err)) => return Err(classify_zbus_error("get_interfaces failed", identity, err)),
        None => return Err(anyhow!("get_interfaces timed out for element {idx}")),
    };
    let role = match role_r {
        Some(Ok(role)) => role,
        Some(Err(err)) => return Err(classify_zbus_error("get_role_name failed", identity, err)),
        None => return Err(anyhow!("get_role_name timed out for element {idx}")),
    };
    let enabled = match state_r {
        Some(Ok(state)) => Some(is_enabled_state(&state)),
        Some(Err(err)) => return Err(classify_zbus_error("get_state failed", identity, err)),
        None => None,
    };
    if enabled == Some(false) {
        return Err(anyhow!("element {idx} is disabled"));
    }
    if !ifaces.contains(Interface::Action) {
        return Err(anyhow!(
            "element {idx} does not advertise a safe activation action"
        ));
    }
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| classify_zbus_error("interface proxies unavailable", identity, e))?;
    let ap = proxies
        .action()
        .await
        .map_err(|e| classify_zbus_error("Action unavailable", identity, e))?;
    let actions = read_action_names(&ap).await;
    let suspected_noop = actions.is_empty() || is_passive_role(&role);
    let chosen = activation_index(&role, &actions).ok_or_else(|| {
        anyhow!("element {idx} does not advertise a safe activation action")
    })?;
    let action = actions.get(chosen).cloned().unwrap_or_default();
    attempt.dispatch();
    let accepted = ap
        .do_action(chosen as i32)
        .await
        .map_err(|e| classify_zbus_error("doAction failed", identity, e))?;
    if !accepted {
        anyhow::bail!("doAction returned false");
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok((action, suspected_noop))
}

pub fn perform_action(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
) -> Result<(String, bool)> {
    perform_action_with_refetch(pid, idx, identity, None)
}

pub fn perform_action_with_refetch(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
) -> Result<(String, bool)> {
    let attempt = InputAttempt::default();
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        let attempt = &attempt;
                        async move { perform_action_direct(&conn, pid, idx, &id, attempt).await }
                    },
                )
                .await;
            }
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = select_indexable_target(&visited, idx, None)?;

            let suspected_noop = target.actions.is_empty() || is_passive_role(&target.role);
            let chosen = activation_index(&target.role, &target.actions).ok_or_else(|| {
                anyhow!("element {idx} does not advertise a safe activation action")
            })?;

            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            let action = target.actions.get(chosen).cloned().unwrap_or_default();
            attempt.dispatch();
            let accepted = ap
                .do_action(chosen as i32)
                .await
                .map_err(|e| anyhow!("doAction failed: {e}"))?;
            if !accepted {
                anyhow::bail!("doAction returned false");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok((action, suspected_noop))
        },
        || {
            Err(anyhow!(
                "perform_action timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    );
    attempt.finish(result)
}

async fn perform_secondary_action_direct(
    conn: &AccessibilityConnection,
    pid: u32,
    idx: usize,
    identity: &AtspiIdentity,
    requested: &str,
) -> Result<String> {
    if requested.is_empty() {
        return Err(anyhow!("secondary action must not be empty"));
    }
    let acc = direct_accessible_for(conn, pid, identity).await?;
    let (state_r, ifaces_r) = tokio::join!(call(acc.get_state()), call(acc.get_interfaces()));
    let ifaces = match ifaces_r {
        Some(Ok(ifaces)) => ifaces,
        Some(Err(err)) => return Err(classify_zbus_error("get_interfaces failed", identity, err)),
        None => return Err(anyhow!("get_interfaces timed out for element {idx}")),
    };
    let enabled = match state_r {
        Some(Ok(state)) => Some(is_enabled_state(&state)),
        Some(Err(err)) => return Err(classify_zbus_error("get_state failed", identity, err)),
        None => None,
    };
    if enabled == Some(false) {
        return Err(anyhow!("element {idx} is disabled"));
    }
    if !ifaces.contains(Interface::Action) {
        return Err(anyhow!(
            "secondary action '{requested}' is unavailable; element exposes no Action interface"
        ));
    }
    let ap = acc
        .proxies()
        .await
        .map_err(|e| classify_zbus_error("interface proxies unavailable", identity, e))?
        .action()
        .await
        .map_err(|e| classify_zbus_error("Action unavailable", identity, e))?;
    let actions = read_action_names(&ap).await;
    let matches = actions
        .iter()
        .enumerate()
        .filter(|(_, action)| action.as_str() == requested)
        .collect::<Vec<_>>();
    let [(action_index, action_name)] = matches.as_slice() else {
        return Err(anyhow!(
            "secondary action '{requested}' is unavailable or ambiguous; advertised actions: {}",
            actions.join(", ")
        ));
    };
    match call(ap.do_action(*action_index as i32)).await {
        Some(Ok(true)) => Ok((*action_name).clone()),
        Some(Ok(false)) => Err(anyhow!("secondary action returned false")),
        Some(Err(error)) => Err(classify_zbus_error("secondary action failed", identity, error)),
        None => Err(anyhow!("secondary action timed out")),
    }
}

pub fn perform_secondary_action(
    pid: u32,
    idx: usize,
    identity: AtspiIdentity,
    requested: &str,
) -> Result<String> {
    perform_secondary_action_with_refetch(pid, idx, identity, None, requested)
}

pub fn perform_secondary_action_with_refetch(
    pid: u32,
    idx: usize,
    identity: AtspiIdentity,
    refetch: Option<&RefetchContext>,
    requested: &str,
) -> Result<String> {
    let requested = requested.to_owned();
    bounded(
        async {
            let conn = shared_connection().await?;
            let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
            with_direct_identity_or_refetch(
                &conn,
                pid,
                &identity,
                refetch,
                refetch_deadline,
                |id| {
                    let conn = conn.clone();
                    let requested = requested.clone();
                    async move {
                        perform_secondary_action_direct(&conn, pid, idx, &id, &requested).await
                    }
                },
            )
            .await
        },
        || Err(anyhow!("secondary action timed out for pid {pid}")),
    )
}

async fn scroll_accessible(
    acc: &AccessibleProxy<'_>,
    identity: Option<&AtspiIdentity>,
    idx: usize,
    direction: &str,
    amount: usize,
    has_value_hint: Option<bool>,
    attempt: &InputAttempt,
) -> Result<()> {
    let has_value = match has_value_hint {
        Some(v) => v,
        None => match call(acc.get_interfaces()).await {
            Some(Ok(ifaces)) => ifaces.contains(Interface::Value),
            Some(Err(err)) => return Err(map_proxy_error("get_interfaces failed", identity, err)),
            None => return Err(anyhow!("get_interfaces timed out for element {idx}")),
        },
    };
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| map_proxy_error("interface proxies unavailable", identity, e))?;
    let wanted = match direction {
        "up" => ["scrollup", "scrollbackward"],
        "left" => ["scrollleft", "scrollbackward"],
        "right" => ["scrollright", "scrollforward"],
        _ => ["scrolldown", "scrollforward"],
    };
    let mut selected = None;
    let mut action_proxy = None;
    if let Ok(action) = proxies.action().await {
        let names = read_action_names(&action).await;
        for (action_index, name) in names.into_iter().enumerate() {
            let normalized: String = name
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .flat_map(|ch| ch.to_lowercase())
                .collect();
            if wanted.iter().any(|candidate| *candidate == normalized) {
                selected = Some(action_index as i32);
                break;
            }
        }
        action_proxy = Some(action);
    }

    if let (Some(action), Some(action_index)) = (action_proxy, selected) {
        for _ in 0..amount.max(1) {
            attempt.dispatch();
            match call(action.do_action(action_index)).await {
                Some(Ok(true)) => {}
                Some(Ok(false)) => return Err(anyhow!("scroll action returned false")),
                Some(Err(e)) => return Err(map_proxy_error("scroll action failed", identity, e)),
                None => return Err(anyhow!("scroll action timed out")),
            }
        }
        return Ok(());
    }

    if has_value {
        let value = proxies
            .value()
            .await
            .map_err(|e| map_proxy_error("Value interface unavailable", identity, e))?;
        let (cur_r, min_r, max_r, inc_r) = tokio::join!(
            call(value.current_value()),
            call(value.minimum_value()),
            call(value.maximum_value()),
            call(value.minimum_increment()),
        );
        let current = match cur_r {
            Some(Ok(v)) => v,
            Some(Err(e)) => return Err(map_proxy_error("scroll value lookup failed", identity, e)),
            None => return Err(anyhow!("scroll value lookup timed out")),
        };
        let minimum = min_r.and_then(|result| result.ok()).unwrap_or(current);
        let maximum = max_r.and_then(|result| result.ok()).unwrap_or(current);
        let increment = inc_r
            .and_then(|result| result.ok())
            .filter(|increment| *increment > 0.0)
            .unwrap_or(1.0);
        let sign = if matches!(direction, "up" | "left") {
            -1.0
        } else {
            1.0
        };
        let next = (current + sign * increment * amount.max(1) as f64).clamp(minimum, maximum);
        attempt.dispatch();
        match call(value.set_current_value(next)).await {
            Some(Ok(())) => return Ok(()),
            Some(Err(e)) => return Err(map_proxy_error("scroll value update failed", identity, e)),
            None => return Err(anyhow!("scroll value update timed out")),
        }
    }

    Err(anyhow!(
        "element {idx} exposes neither directional scroll actions nor Value"
    ))
}

/// Invoke an indexed scroll target's directional AT-SPI action.
///
/// Chromium exposes scrollable web regions as named actions such as
/// `scrollDown`/`scrollForward`; using that accessibility route avoids the
/// X11 `Button5` event path that Chromium silently drops in background mode.
pub fn scroll_element(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    direction: &str,
    amount: usize,
) -> Result<()> {
    scroll_element_with_refetch(pid, idx, identity, None, direction, amount)
}

pub fn scroll_element_with_refetch(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
    direction: &str,
    amount: usize,
) -> Result<()> {
    let attempt = InputAttempt::default();
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        let attempt = &attempt;
                        async move {
                            let acc = direct_accessible_for(&conn, pid, &id).await?;
                            scroll_accessible(&acc, Some(&id), idx, direction, amount, None, attempt)
                                .await
                        }
                    },
                )
                .await;
            }
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = select_indexable_target(&visited, idx, None)?;
            scroll_accessible(
                &target.acc,
                None,
                idx,
                direction,
                amount,
                Some(target.has_value),
                &attempt,
            )
            .await
        },
        || Err(anyhow!("scroll_element timed out for pid {pid}")),
    );
    attempt.finish(result)
}

async fn focus_accessible(
    acc: &AccessibleProxy<'_>,
    identity: Option<&AtspiIdentity>,
    idx: usize,
) -> Result<bool> {
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| map_proxy_error("interface proxies unavailable", identity, e))?;
    let component = proxies
        .component()
        .await
        .map_err(|e| map_proxy_error("Component interface unavailable", identity, e))?;
    let accepted = match call(component.grab_focus()).await {
        Some(Ok(focused)) => focused,
        Some(Err(e)) => {
            return Err(map_proxy_error(
                &format!("Component.GrabFocus failed for element {idx}"),
                identity,
                e,
            ))
        }
        None => return Err(anyhow!("Component.GrabFocus timed out for element {idx}")),
    };
    if !accepted {
        return Ok(false);
    }

    let settle_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    while tokio::time::Instant::now() < settle_deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(100), acc.get_state()).await {
            Ok(Ok(state)) if state.contains(State::Focused) => return Ok(true),
            _ => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
    Ok(false)
}

/// Give an indexed element keyboard focus through AT-SPI Component.GrabFocus
/// without activating or raising its toplevel window.
pub fn focus_element(pid: u32, idx: usize, identity: Option<AtspiIdentity>) -> Result<bool> {
    focus_element_with_refetch(pid, idx, identity, None)
}

pub fn focus_element_with_refetch(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
) -> Result<bool> {
    bounded(
        async {
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        async move {
                            let acc = direct_accessible_for(&conn, pid, &id).await?;
                            focus_accessible(&acc, Some(&id), idx).await
                        }
                    },
                )
                .await;
            }
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = select_indexable_target(&visited, idx, None)?;
            focus_accessible(&target.acc, None, idx).await
        },
        || Err(anyhow!("focus_element timed out for pid {pid}")),
    )
}

/// Resolve a window-local pixel `(win_x, win_y)` to the deepest actionable
/// AT-SPI element covering it and perform its primary action.
///
/// This is the no-focus-steal way to land a *pixel* click on toolkits that drop
/// synthetic X11 pointer events. GTK3/4 take input via XInput2, so neither the
/// background `XSendEvent` path (synthetic, `send_event=True` — toolkits ignore
/// it) nor XTEST (its core events don't reach an XI2-only client; on a headless
/// Xvfb it also can't move a real device) actually clicks a GTK button. AT-SPI
/// `doAction` does, without activating or raising the window — the same path the
/// `element_index` click already uses, here driven by coordinates instead.
///
/// Hit-testing uses `Component.GetExtents(CoordType::Window)` so the caller's
/// window-local coordinates are compared directly against window-local widget
/// bounds — no screen-origin guessing. The smallest-area containing node wins so
/// a click lands on the button, not its enclosing panel. Returns `Ok(Some(action))`
/// when an element was actuated, `Ok(None)` when no actionable element covers the
/// point (the caller then falls back to the synthetic X11 path).
pub fn perform_action_at_point(pid: u32, win_x: i32, win_y: i32) -> Result<Option<String>> {
    let attempt = InputAttempt::default();
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            let visited = match collect_visited(&conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };

            // Collect actionable nodes whose window-local bounds contain the point,
            // then let `select_click_target` pick the innermost *real actuator* —
            // preferring a button over its slightly-smaller inner label (GTK4 nests
            // one inside every button; an area-only pick lands on the inert label
            // and `do_action` silently no-ops). Pre-order keeps containers ahead of
            // children, but the area/role split is what actually disambiguates.
            let mut frames: Vec<(usize, i32, i32, u32, u32, bool)> = Vec::new();
            for (i, v) in visited.iter().enumerate() {
                if v.actions.is_empty() || !v.has_component {
                    continue;
                }
                let Some(Ok(proxies)) = call(v.acc.proxies()).await else {
                    continue;
                };
                let Some(Ok(comp)) = call(proxies.component()).await else {
                    continue;
                };
                let Some(Ok((x, y, w, h))) = call(comp.get_extents(CoordType::Window)).await else {
                    continue;
                };
                if w <= 0 || h <= 0 {
                    continue;
                }
                frames.push((i, x, y, w as u32, h as u32, is_passive_role(&v.role)));
            }

            let Some(idx) = select_click_target(&frames, win_x, win_y) else {
                return Ok(None);
            };
            let target = &visited[idx];
            let Some(chosen) = activation_index(&target.role, &target.actions) else {
                return Ok(None);
            };
            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            attempt.dispatch();
            let accepted = ap
                .do_action(chosen as i32)
                .await
                .map_err(|e| anyhow!("doAction failed: {e}"))?;
            if !accepted {
                anyhow::bail!("doAction returned false");
            }
            Ok(target.actions.get(chosen).cloned())
        },
        || Err(anyhow!("perform_action_at_point timed out for pid {pid}")),
    );
    attempt.finish(result)
}

/// Map a screen pixel to the smallest indexable element using the same
/// reconstructed X11 frame as observation, then perform its primary action.
/// GTK4's raw Screen extents can be (0,0); the window-relative reconstruction
/// avoids actuating a passive inner label instead of its containing control.
/// Returns None when no accessible element covers the point.
pub fn perform_action_at_screen_point(
    pid: u32,
    xid: u64,
    screen_x: i32,
    screen_y: i32,
) -> Result<Option<String>> {
    let attempt = InputAttempt::default();
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            let (visited, frame, _) =
                match collect_visited_bounded(&conn, pid, xid, None, None).await? {
                    Some(walked) => walked,
                    None => return Ok(None),
                };
            let Some(frame) = frame else {
                return Ok(None);
            };

            // Reconstruct each indexable element's SCREEN frame the same way
            // get_window_state does: WINDOW-relative extents (GTK4 reports these
            // correctly; Screen is (0,0)) plus the window's screen origin (the
            // X11 _GTK_FRAME_EXTENTS). When no
            // offset resolves, fall back to CoordType::Screen (correct on Qt/GTK3).
            let offset = window_to_screen_offset(pid, xid, None);
            let coord = if offset.is_some() {
                CoordType::Window
            } else {
                CoordType::Screen
            };
            let (ox, oy) = offset.unwrap_or((0, 0));

            // (element_index, x, y, w, h, is_passive_label) over the SAME indexable
            // list `perform_action`/`get_window_state` use, so the chosen index
            // maps straight back to a verified `element_index` actuation.
            let action_nodes: Vec<&Visited> = visited
                .iter()
                .filter(|v| is_indexable(v) && v.frame_ordinal == frame)
                .collect();
            let mut frames: Vec<(usize, i32, i32, u32, u32, bool)> = Vec::new();
            for (idx, node) in action_nodes.iter().enumerate() {
                if !node.has_component
                    || crate::at_point_policy::is_top_level_shell_role(&node.role)
                {
                    continue;
                }
                let Some(Ok(proxies)) = call(node.acc.proxies()).await else {
                    continue;
                };
                let Some(Ok(comp)) = call(proxies.component()).await else {
                    continue;
                };
                let Some(Ok((x, y, w, h))) = call(comp.get_extents(coord)).await else {
                    continue;
                };
                if x == i32::MIN || y == i32::MIN || w <= 1 || h <= 1 {
                    continue;
                }
                frames.push((
                    idx,
                    x + ox,
                    y + oy,
                    w as u32,
                    h as u32,
                    is_passive_role(&node.role),
                ));
            }

            let Some(idx) = select_click_target(&frames, screen_x, screen_y) else {
                return Ok(None);
            };
            let target = action_nodes[idx];
            if matches!(
                target.role.to_ascii_lowercase().as_str(),
                "entry" | "text" | "password text" | "combo box" | "editable text"
            ) {
                return Ok(None);
            }
            let Some(chosen) = activation_index(&target.role, &target.actions) else {
                return Ok(None);
            };
            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            attempt.dispatch();
            let accepted = ap
                .do_action(chosen as i32)
                .await
                .map_err(|e| anyhow!("doAction failed: {e}"))?;
            if !accepted {
                anyhow::bail!("doAction returned false");
            }
            Ok(target.actions.get(chosen).cloned())
        },
        || {
            Err(anyhow!(
                "perform_action_at_screen_point timed out for pid {pid}"
            ))
        },
    );
    attempt.finish(result)
}

/// Roles that draw text/graphics but don't *do* anything when actuated. GTK4
/// nests a `label` inside every `button` with a near-identical (slightly
/// smaller) frame, so an area-only hit-test lands on the inert label —
/// `do_action` is a silent no-op (the "false success"). Treat these as
/// last-resort click targets.
fn is_passive_role(role: &str) -> bool {
    matches!(
        role,
        "label" | "static" | "static text" | "separator" | "filler" | "image" | "icon"
    )
}

/// Pick the `element_index` to actuate for a click at `(px, py)`. `frames` are
/// `(element_index, x, y, w, h, is_passive_label)` in the same coordinate space
/// as the point. Prefers the smallest covering *real actuator*; only falls back
/// to a passive label if nothing else covers the point. Smallest-area within a
/// class wins so the click lands on the button, not its enclosing panel.
/// Right/bottom edges are exclusive (`px < x + w`). `None` if nothing covers it.
fn select_click_target(
    frames: &[(usize, i32, i32, u32, u32, bool)],
    px: i32,
    py: i32,
) -> Option<usize> {
    let mut best_active: Option<(i64, usize)> = None;
    let mut best_passive: Option<(i64, usize)> = None;
    for &(idx, x, y, w, h, passive) in frames {
        let (w, h) = (w as i32, h as i32);
        if px >= x && px < x + w && py >= y && py < y + h {
            let area = (w as i64) * (h as i64);
            let slot = if passive {
                &mut best_passive
            } else {
                &mut best_active
            };
            if slot.map(|(a, _)| area < a).unwrap_or(true) {
                *slot = Some((area, idx));
            }
        }
    }
    best_active.or(best_passive).map(|(_, idx)| idx)
}

const OPTION_SCAN_CAP: usize = 200;

fn is_option_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu item" | "check menu item" | "radio menu item" | "list item" | "option"
    )
}

/// A combo box's options live in a child menu (GTK) or list (Qt).
fn is_option_container_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu" | "popup menu" | "list" | "list box" | "window"
    )
}

/// Index of the option `value` names: an exact match first, then one that
/// differs only in case or surrounding space.
pub fn match_option(names: &[String], value: &str) -> Option<usize> {
    let wanted = value.trim().to_lowercase();
    let mut found = names
        .iter()
        .enumerate()
        .filter(|(_, name)| name.trim().to_lowercase() == wanted);
    let index = found.next()?.0;
    found.next().is_none().then_some(index)
}

struct OptionNode {
    oref: RawObjectRef,
    name: String,
    /// Position among its container's children: the model row of a GTK
    /// combo box, which its `Selection.SelectChild` takes.
    index: i32,
}

/// The options under `oref`: item children, or the items of its popup menu
/// or list child (one level down), in order.
async fn list_options(conn: &AccessibilityConnection, oref: &RawObjectRef) -> Vec<OptionNode> {
    let zconn = conn.connection();
    let mut options = Vec::new();
    let Some(Ok(children)) = call(raw_children(zconn, oref)).await else {
        return options;
    };
    for (position, child) in children.into_iter().enumerate() {
        if options.len() >= OPTION_SCAN_CAP {
            break;
        }
        let Some(Ok(acc)) = call(accessible_for(conn, &child)).await else {
            continue;
        };
        let role = call(acc.get_role_name())
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
        if is_option_role(&role) {
            let name = call(acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            options.push(OptionNode {
                oref: child,
                name,
                index: position as i32,
            });
            continue;
        }
        if !is_option_container_role(&role) {
            continue;
        }
        let Some(Ok(items)) = call(raw_children(zconn, &child)).await else {
            continue;
        };
        for (index, item) in items.into_iter().enumerate() {
            if options.len() >= OPTION_SCAN_CAP {
                break;
            }
            let Some(Ok(item_acc)) = call(accessible_for(conn, &item)).await else {
                continue;
            };
            let item_role = call(item_acc.get_role_name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            if !is_option_role(&item_role) {
                continue;
            }
            let name = call(item_acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            options.push(OptionNode {
                oref: item,
                name,
                index: index as i32,
            });
        }
    }
    options
}

fn parse_toggle_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" | "checked" => Some(true),
        "false" | "0" | "off" | "no" | "unchecked" => Some(false),
        _ => None,
    }
}

fn is_toggle_set_value_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box"
            | "checkbox"
            | "radio button"
            | "toggle button"
            | "switch"
            | "check menu item"
            | "radio menu item"
    )
}

async fn read_live_text(proxies: &atspi::proxy::proxy_ext::Proxies<'_>) -> Option<String> {
    let tp = call(proxies.text()).await?.ok()?;
    let count = call(tp.character_count()).await?.ok()?;
    if count <= 0 {
        return Some(String::new());
    }
    call(tp.get_text(0, count.min(65_536))).await?.ok()
}

async fn set_value_on_accessible(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    identity: Option<&AtspiIdentity>,
    idx: usize,
    value: &str,
    attempt: &InputAttempt,
) -> Result<()> {
    let (role_r, state_r, ifaces_r) = tokio::join!(
        call(acc.get_role_name()),
        call(acc.get_state()),
        call(acc.get_interfaces()),
    );
    let role = match role_r {
        Some(Ok(r)) => r,
        Some(Err(e)) => return Err(map_proxy_error("get_role_name failed", identity, e)),
        None => return Err(anyhow!("get_role_name timed out for element {idx}")),
    };
    let ifaces = match ifaces_r {
        Some(Ok(i)) => i,
        Some(Err(e)) => return Err(map_proxy_error("get_interfaces failed", identity, e)),
        None => return Err(anyhow!("get_interfaces timed out for element {idx}")),
    };
    let initial_state = match state_r {
        Some(Ok(s)) => Some(s),
        Some(Err(e)) => return Err(map_proxy_error("get_state failed", identity, e)),
        None => None,
    };
    let role_lower = role.trim().to_ascii_lowercase();
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| map_proxy_error("interface proxies unavailable", identity, e))?;

    if role_lower == "combo box" {
        let source = RawObjectRef {
            name: acc.inner().destination().to_string(),
            path: acc.inner().path().to_string(),
        };
        let options = list_options(conn, &source).await;
        let names = options
            .iter()
            .map(|option| option.name.clone())
            .collect::<Vec<_>>();
        let index = match_option(&names, value).ok_or_else(|| {
            anyhow!("not_settable: no unique combo option matching {value:?}; options: {names:?}")
        })?;
        let selection = proxies
            .selection()
            .await
            .map_err(|e| anyhow!("not_settable: Selection unavailable: {e}"))?;
        attempt.dispatch();
        let selected_ok = selection
            .select_child(options[index].index)
            .await
            .map_err(|e| map_proxy_error("Selection.SelectChild failed", identity, e))?;
        if !selected_ok {
            return Err(anyhow!(
                "write_not_applied: Selection.SelectChild was refused"
            ));
        }
        // Poll up to 5 x 40ms for the selection readback to settle.
        let mut matched = false;
        for poll in 0..=SET_VALUE_POLL_ATTEMPTS {
            if let Some(Ok(child)) = call(selection.get_selected_child(0)).await {
                if let Some(selected_ref) = RawObjectRef::from_atspi(&child) {
                    if let Ok(selected_acc) = accessible_for(conn, &selected_ref).await {
                        if matches!(call(selected_acc.name()).await, Some(Ok(ref n)) if n == &options[index].name)
                        {
                            matched = true;
                            break;
                        }
                    }
                }
            }
            if poll < SET_VALUE_POLL_ATTEMPTS {
                tokio::time::sleep(SET_VALUE_POLL_INTERVAL).await;
            }
        }
        if !matched {
            return Err(anyhow!(
                "write_not_applied: combo selection readback differs"
            ));
        }
        return Ok(());
    }

    if is_toggle_set_value_role(&role_lower) {
        let desired = parse_toggle_bool(value).ok_or_else(|| {
            anyhow!("not_settable: expected boolean value for {role:?}, got {value:?}")
        })?;
        let current = initial_state
            .as_ref()
            .map(|s| s.contains(State::Checked) || s.contains(State::Pressed));
        if current == Some(desired) {
            return Ok(());
        }
        let ap = proxies
            .action()
            .await
            .map_err(|e| map_proxy_error("not_settable: Action unavailable", identity, e))?;
        let actions = read_action_names(&ap).await;
        let chosen = activation_index(&role, &actions).ok_or_else(|| {
            anyhow!("not_settable: toggle element {idx} advertises no safe activation action")
        })?;
        attempt.dispatch();
        let accepted = ap
            .do_action(chosen as i32)
            .await
            .map_err(|e| map_proxy_error("toggle doAction failed", identity, e))?;
        if !accepted {
            return Err(anyhow!("write_not_applied: toggle doAction returned false"));
        }
        let mut settled = false;
        for poll in 0..=SET_VALUE_POLL_ATTEMPTS {
            if let Some(Ok(state)) = call(acc.get_state()).await {
                let now_checked = state.contains(State::Checked) || state.contains(State::Pressed);
                if now_checked == desired {
                    settled = true;
                    break;
                }
            }
            if poll < SET_VALUE_POLL_ATTEMPTS {
                tokio::time::sleep(SET_VALUE_POLL_INTERVAL).await;
            }
        }
        if !settled {
            return Err(anyhow!(
                "write_not_applied: toggle state did not settle to {desired}"
            ));
        }
        return Ok(());
    }

    // SetValue is a focus-free accessibility operation. Do not call
    // Component.GrabFocus here: GTK may activate and raise the entire
    // toplevel in response, violating the background contract. Toolkits
    // that expose EditableText only while focused must return an honest
    // unsupported error rather than changing desktop focus implicitly.
    if ifaces.contains(Interface::EditableText) {
        if let Ok(et) = proxies.editable_text().await {
            let can_readback =
                ifaces.contains(Interface::Text) && !role_lower.contains("password");
            let before = if can_readback {
                read_live_text(&proxies).await
            } else {
                None
            };
            attempt.dispatch();
            let accepted = et
                .set_text_contents(value)
                .await
                .map_err(|e| map_proxy_error("SetTextContents failed", identity, e))?;
            if !accepted {
                return Err(anyhow!("AT-SPI SetTextContents returned false"));
            }
            if can_readback {
                let mut last_read = None;
                for poll in 0..=SET_VALUE_POLL_ATTEMPTS {
                    if let Some(current) = read_live_text(&proxies).await {
                        if current == value {
                            return Ok(());
                        }
                        last_read = Some(current);
                    }
                    if poll < SET_VALUE_POLL_ATTEMPTS {
                        tokio::time::sleep(SET_VALUE_POLL_INTERVAL).await;
                    }
                }
                if let (Some(prev), Some(after)) = (before, last_read) {
                    if prev == after && after != value {
                        return Err(anyhow!(
                            "write_not_applied: EditableText value did not change after SetTextContents"
                        ));
                    }
                }
            }
            return Ok(());
        }
    }

    if ifaces.contains(Interface::Value) {
        let v: f64 = value
            .parse()
            .map_err(|_| anyhow!("value '{value}' is not numeric for a Value element"))?;
        let value_proxy = proxies
            .value()
            .await
            .map_err(|e| map_proxy_error("Value unavailable", identity, e))?;
        let before = call(value_proxy.current_value()).await.and_then(Result::ok);
        attempt.dispatch();
        value_proxy
            .set_current_value(v)
            .await
            .map_err(|e| map_proxy_error("setCurrentValue failed", identity, e))?;
        let mut last_read = None;
        for poll in 0..=SET_VALUE_POLL_ATTEMPTS {
            if let Some(Ok(cur)) = call(value_proxy.current_value()).await {
                if (cur - v).abs() <= 1e-6 {
                    return Ok(());
                }
                last_read = Some(cur);
            }
            if poll < SET_VALUE_POLL_ATTEMPTS {
                tokio::time::sleep(SET_VALUE_POLL_INTERVAL).await;
            }
        }
        if let (Some(prev), Some(after)) = (before, last_read) {
            if (prev - after).abs() <= 1e-6 && (after - v).abs() > 1e-6 {
                return Err(anyhow!(
                    "write_not_applied: Value did not change after setCurrentValue"
                ));
            }
        }
        return Ok(());
    }

    Err(anyhow!(
        "element {idx} exposes neither EditableText nor Value"
    ))
}

pub fn set_value(pid: u32, idx: usize, identity: Option<AtspiIdentity>, value: &str) -> Result<()> {
    set_value_with_refetch(pid, idx, identity, None, value)
}

pub fn set_value_with_refetch(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
    value: &str,
) -> Result<()> {
    let attempt = InputAttempt::default();
    attempt.finish(bounded(
        async {
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        let attempt = &attempt;
                        async move {
                            let acc = direct_accessible_for(&conn, pid, &id).await?;
                            set_value_on_accessible(&conn, &acc, Some(&id), idx, value, attempt)
                                .await
                        }
                    },
                )
                .await;
            }
            let visited = collect_visited(&conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = select_indexable_target(&visited, idx, None)?;
            set_value_on_accessible(&conn, &target.acc, None, idx, value, &attempt).await
        },
        || {
            Err(anyhow!(
                "set_value timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    ))
}

async fn read_state_from_accessible(
    acc: &AccessibleProxy<'_>,
    identity: Option<&AtspiIdentity>,
    fields: &[String],
) -> Result<serde_json::Value> {
    let (role_r, states_r, ifaces_r) = tokio::join!(
        acc.get_role_name(),
        acc.get_state(),
        acc.get_interfaces(),
    );
    let role = role_r.map_err(|e| map_proxy_error("get_role_name failed", identity, e))?;
    let states = states_r.ok();
    let interfaces = ifaces_r.map_err(|e| map_proxy_error("get_interfaces failed", identity, e))?;
    let has_editable = interfaces.contains(Interface::EditableText);
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| map_proxy_error("interface proxies unavailable", identity, e))?;
    let mut result = serde_json::json!({"role": role, "editable": has_editable});
    for field in fields {
        let value = match field.as_str() {
            "value" if interfaces.contains(Interface::Value) => match proxies.value().await {
                Ok(value) => value
                    .current_value()
                    .await
                    .ok()
                    .map(|value| serde_json::json!(value)),
                Err(_) => None,
            },
            "value"
                if interfaces.contains(Interface::Text)
                    && !role.to_ascii_lowercase().contains("password") =>
            {
                if let Ok(text) = proxies.text().await {
                    if let Ok(count) = text.character_count().await {
                        text.get_text(0, count)
                            .await
                            .ok()
                            .map(serde_json::Value::String)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            "checked"
                if role.contains("check")
                    || role.contains("radio")
                    || role.contains("toggle")
                    || role.contains("switch") =>
            {
                states
                    .as_ref()
                    .filter(|state| !state.contains(State::Indeterminate))
                    .map(|state| {
                        serde_json::json!(
                            state.contains(State::Checked) || state.contains(State::Pressed)
                        )
                    })
            }
            "selected" => states
                .as_ref()
                .filter(|state| state.contains(State::Selectable))
                .map(|state| serde_json::json!(state.contains(State::Selected))),
            "expanded" => states
                .as_ref()
                .filter(|state| state.contains(State::Expandable))
                .map(|state| serde_json::json!(state.contains(State::Expanded))),
            _ => None,
        };
        if let Some(value) = value {
            result[field] = value;
        }
    }
    result["readable"] = serde_json::json!(fields.iter().any(|field| result.get(field).is_some()));
    Ok(result)
}

pub(crate) fn read_element_state(
    pid: u32,
    xid: u64,
    index: Option<usize>,
    identity: Option<AtspiIdentity>,
    focused: bool,
    fields: &[String],
    deadline: std::time::Instant,
) -> Result<serde_json::Value> {
    read_element_state_with_refetch(pid, xid, index, identity, None, focused, fields, deadline)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_element_state_with_refetch(
    pid: u32,
    xid: u64,
    index: Option<usize>,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
    focused: bool,
    fields: &[String],
    deadline: std::time::Instant,
) -> Result<serde_json::Value> {
    runtime().block_on(async {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let tokio_deadline = tokio::time::Instant::now() + remaining;
        tokio::time::timeout(remaining, async {
            if !crate::x11::window_belongs_to_pid(xid, pid) {
                return Err(anyhow!("window is no longer owned by the requested pid"));
            }
            let conn = shared_connection().await?;
            if let (Some(_), Some(identity)) = (index, identity) {
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    tokio_deadline,
                    |id| {
                        let conn = conn.clone();
                        async move {
                            let acc = direct_accessible_for(&conn, pid, &id).await?;
                            read_state_from_accessible(&acc, Some(&id), fields).await
                        }
                    },
                )
                .await;
            }
            let (visited, frame, _) = collect_visited_bounded(&conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application"))?;
            let frame = frame.ok_or_else(|| anyhow!("window has no exact AT-SPI frame"))?;
            let target = if let Some(index) = index {
                let target = select_indexable_target_in_frame(&visited, index, None, Some(frame))?;
                if target.frame_ordinal != frame {
                    return Err(anyhow!("element belongs to another window"));
                }
                target
            } else if focused {
                visited
                    .iter()
                    .find(|node| node.frame_ordinal == frame && node.focused && node.has_editable)
                    .ok_or_else(|| anyhow!("no focused editable in requested window"))?
            } else {
                return Err(anyhow!("element token or focused:true is required"));
            };
            read_state_from_accessible(&target.acc, None, fields).await
        })
        .await
        .map_err(|_| anyhow!("element read timed out"))?
    })
}

async fn get_bounds_from_accessible(
    acc: &AccessibleProxy<'_>,
    identity: Option<&AtspiIdentity>,
    pid: u32,
    xid: u64,
    window_title: Option<&str>,
    idx: usize,
) -> Result<(i32, i32, u32, u32)> {
    let ifaces = match call(acc.get_interfaces()).await {
        Some(Ok(i)) => i,
        Some(Err(e)) => return Err(map_proxy_error("get_interfaces failed", identity, e)),
        None => return Err(anyhow!("get_interfaces timed out for element {idx}")),
    };
    if !ifaces.contains(Interface::Component) {
        return Err(anyhow!("element {idx} exposes no Component interface"));
    }
    let comp = acc
        .proxies()
        .await
        .map_err(|e| map_proxy_error("interface proxies unavailable", identity, e))?
        .component()
        .await
        .map_err(|e| map_proxy_error("Component unavailable", identity, e))?;
    match window_to_screen_offset(pid, xid, window_title) {
        Some((ox, oy)) => {
            let (x, y, w, h) = comp
                .get_extents(CoordType::Window)
                .await
                .map_err(|e| map_proxy_error("getExtents failed", identity, e))?;
            Ok((x + ox, y + oy, w.max(0) as u32, h.max(0) as u32))
        }
        None => {
            let (x, y, w, h) = comp
                .get_extents(CoordType::Screen)
                .await
                .map_err(|e| map_proxy_error("getExtents failed", identity, e))?;
            Ok((x, y, w.max(0) as u32, h.max(0) as u32))
        }
    }
}

pub fn get_element_bounds(
    pid: u32,
    idx: usize,
    identity: Option<AtspiIdentity>,
) -> Result<(i32, i32, u32, u32)> {
    get_element_bounds_in_window(pid, idx, 0, identity)
}

pub(crate) fn get_element_bounds_in_window(
    pid: u32,
    idx: usize,
    xid: u64,
    identity: Option<AtspiIdentity>,
) -> Result<(i32, i32, u32, u32)> {
    get_element_bounds_in_window_with_refetch(pid, idx, xid, identity, None)
}

pub(crate) fn get_element_bounds_in_window_with_refetch(
    pid: u32,
    idx: usize,
    xid: u64,
    identity: Option<AtspiIdentity>,
    refetch: Option<&RefetchContext>,
) -> Result<(i32, i32, u32, u32)> {
    bounded(
        async {
            if xid != 0 && !crate::x11::window_belongs_to_pid(xid, pid) {
                return Err(anyhow!("window {xid} is not owned by pid {pid}"));
            }
            let conn = shared_connection().await?;
            if let Some(identity) = identity {
                let refetch_deadline = tokio::time::Instant::now() + REFETCH_BUDGET;
                return with_direct_identity_or_refetch(
                    &conn,
                    pid,
                    &identity,
                    refetch,
                    refetch_deadline,
                    |id| {
                        let conn = conn.clone();
                        async move {
                            let acc = direct_accessible_for(&conn, pid, &id).await?;
                            get_bounds_from_accessible(&acc, Some(&id), pid, xid, None, idx).await
                        }
                    },
                )
                .await;
            }
            let (visited, only_frame, _) = collect_visited_bounded(&conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            if xid != 0 && only_frame.is_none() {
                return Err(anyhow!(
                    "window {xid} could not be correlated to an AT-SPI frame"
                ));
            }
            let target = select_indexable_target_in_frame(&visited, idx, None, only_frame)?;
            if xid != 0 && only_frame != Some(target.frame_ordinal) {
                return Err(anyhow!("element {idx} does not belong to window {xid}"));
            }
            if !target.has_component {
                return Err(anyhow!("element {idx} exposes no Component interface"));
            }
            let comp = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .component()
                .await
                .map_err(|e| anyhow!("Component unavailable: {e}"))?;
            match window_to_screen_offset(pid, xid, None) {
                Some((ox, oy)) => {
                    let (x, y, w, h) = comp
                        .get_extents(CoordType::Window)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    Ok((x + ox, y + oy, w.max(0) as u32, h.max(0) as u32))
                }
                None => {
                    let (x, y, w, h) = comp
                        .get_extents(CoordType::Screen)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    Ok((x, y, w.max(0) as u32, h.max(0) as u32))
                }
            }
        },
        || {
            Err(anyhow!(
                "get_element_bounds timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

fn bounds_center_in_window(
    elem_bounds: (i32, i32, i32, i32),
    window_bounds: Option<(i32, i32, i32, i32)>,
) -> bool {
    let (ex, ey, ew, eh) = elem_bounds;
    if ex == i32::MIN || ey == i32::MIN || ew <= 0 || eh <= 0 {
        return false;
    }
    let Some((wx, wy, ww, wh)) = window_bounds else {
        return true;
    };
    if ww <= 0 || wh <= 0 {
        return true;
    }
    let cx = ex + ew / 2;
    let cy = ey + eh / 2;
    cx >= wx && cx < wx + ww && cy >= wy && cy < wy + wh
}

/// Ask an AT-SPI element to scroll itself into view via
/// `Component.ScrollTo(ScrollType::Anywhere)`, wait 80ms for layout to settle,
/// and return its fresh live screen extents `(x, y, width, height)` if valid
/// (and centered within `window_bounds` when provided).
pub fn scroll_element_into_view(
    pid: u32,
    window_title: Option<&str>,
    window_bounds: Option<(i32, i32, i32, i32)>,
    identity: &AtspiIdentity,
) -> anyhow::Result<Option<(i32, i32, i32, i32)>> {
    let identity = identity.clone();
    let window_title = window_title.map(str::to_owned);
    bounded(
        async move {
            let conn = shared_connection().await?;
            let acc = direct_accessible_for(&conn, pid, &identity).await?;
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| classify_zbus_error("interface proxies unavailable", &identity, e))?;
            let comp = proxies
                .component()
                .await
                .map_err(|e| classify_zbus_error("Component unavailable", &identity, e))?;
            match call(comp.scroll_to(ScrollType::Anywhere)).await {
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    return Err(classify_zbus_error("Component.ScrollTo failed", &identity, e));
                }
                None => return Err(anyhow!("Component.ScrollTo timed out")),
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            let (x, y, w, h) = match window_to_screen_offset(pid, 0, window_title.as_deref()) {
                Some((ox, oy)) => {
                    let (x, y, w, h) = comp
                        .get_extents(CoordType::Window)
                        .await
                        .map_err(|e| classify_zbus_error("getExtents failed", &identity, e))?;
                    (x + ox, y + oy, w, h)
                }
                None => comp
                    .get_extents(CoordType::Screen)
                    .await
                    .map_err(|e| classify_zbus_error("getExtents failed", &identity, e))?,
            };
            if bounds_center_in_window((x, y, w, h), window_bounds) {
                Ok(Some((x, y, w, h)))
            } else {
                Ok(None)
            }
        },
        || Err(anyhow!("scroll_element_into_view timed out for pid {pid}")),
    )
}

/// Find the unique Unicode character range `(start_char, end_char)` of `needle`
/// inside `haystack` (AT-SPI `Text` selection offsets count Unicode scalar
/// values, not UTF-8 bytes).
fn find_unique_char_range(haystack: &str, needle: &str) -> Result<(i32, i32)> {
    if needle.is_empty() {
        anyhow::bail!("select_text target text must not be empty");
    }
    let mut matches = haystack.match_indices(needle);
    let Some((byte_start, _)) = matches.next() else {
        anyhow::bail!("text {needle:?} was not found in element");
    };
    let extra = matches.count();
    if extra > 0 {
        anyhow::bail!(
            "text {needle:?} is ambiguous in element ({} matches)",
            extra + 1
        );
    }
    let start_char = haystack[..byte_start].chars().count();
    let end_char = start_char + needle.chars().count();
    let start_i32 = i32::try_from(start_char)
        .map_err(|_| anyhow!("text selection start offset overflows i32"))?;
    let end_i32 = i32::try_from(end_char)
        .map_err(|_| anyhow!("text selection end offset overflows i32"))?;
    Ok((start_i32, end_i32))
}

/// Select a unique substring `text` inside an element via the AT-SPI `Text`
/// interface (`GetText` → unique character range → `SetSelection`/`AddSelection`).
pub fn select_text_in_element(
    pid: u32,
    identity: &AtspiIdentity,
    text: &str,
) -> anyhow::Result<()> {
    if text.is_empty() {
        anyhow::bail!("select_text target text must not be empty");
    }
    let identity = identity.clone();
    let needle = text.to_owned();
    bounded(
        async move {
            let conn = shared_connection().await?;
            let acc = direct_accessible_for(&conn, pid, &identity).await?;
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| classify_zbus_error("interface proxies unavailable", &identity, e))?;
            let tp = proxies
                .text()
                .await
                .map_err(|e| classify_zbus_error("Text interface unavailable", &identity, e))?;
            let count = tp
                .character_count()
                .await
                .map_err(|e| classify_zbus_error("Text.CharacterCount failed", &identity, e))?;
            if count <= 0 {
                anyhow::bail!("element contains no text");
            }
            let full_text = tp
                .get_text(0, count)
                .await
                .map_err(|e| classify_zbus_error("Text.GetText failed", &identity, e))?;
            let (start, end) = find_unique_char_range(&full_text, &needle)?;
            let n_selections = call(tp.get_n_selections())
                .await
                .and_then(Result::ok)
                .unwrap_or(0);
            if n_selections > 0 {
                if matches!(tp.set_selection(0, start, end).await, Ok(true)) {
                    return Ok(());
                }
                for sel_idx in (0..n_selections).rev() {
                    let _ = tp.remove_selection(sel_idx).await;
                }
                let added = tp
                    .add_selection(start, end)
                    .await
                    .map_err(|e| classify_zbus_error("Text.AddSelection failed", &identity, e))?;
                if added {
                    return Ok(());
                }
            } else {
                let added = tp
                    .add_selection(start, end)
                    .await
                    .map_err(|e| classify_zbus_error("Text.AddSelection failed", &identity, e))?;
                if added {
                    return Ok(());
                }
                if matches!(tp.set_selection(0, start, end).await, Ok(true)) {
                    return Ok(());
                }
            }
            Err(anyhow!("AT-SPI Text selection was refused"))
        },
        || Err(anyhow!("select_text_in_element timed out for pid {pid}")),
    )
}

/// Real on-screen origin (root-relative top-left) of an X11 window, or `None`
/// if it can't be resolved. Mirrors `list_windows`' geometry path.
fn x11_window_origin(xid: u64) -> Option<(i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let window = xid as u32;
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let trans = conn
        .translate_coordinates(window, geom.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((trans.dst_x as i32, trans.dst_y as i32))
}

fn x11_top_level_geometry(xid: u64) -> Option<(i32, i32, i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let mut window = xid as u32;
    loop {
        let tree = conn.query_tree(window).ok()?.reply().ok()?;
        if tree.parent == tree.root || tree.parent == x11rb::NONE {
            break;
        }
        window = tree.parent;
    }
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((
        i32::from(geom.x),
        i32::from(geom.y),
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

/// Read the GTK4 client-side-decoration shadow inset from the X11
/// `_GTK_FRAME_EXTENTS` property (`CARDINAL[4]` = left, right, top, bottom).
///
/// A GTK4 window is an outer X11 window whose *visible content* starts `left`
/// px in and `top` px down — the rest is the invisible CSD shadow. AT-SPI
/// `CoordType::Window` coordinates are relative to that content origin, so
/// reconstructing true screen coords needs this inset added to the X11 window
/// origin. Returns `None` (treated as no inset, i.e. `(0,0)`) for non-GTK /
/// server-side-decorated windows that don't set the property — which is also
/// how we tell GTK4-CSD apart from everyone else.
fn gtk_frame_extents(xid: u64) -> Option<(i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    // only_if_exists=true → atom is 0 when no client ever set the property.
    let atom = conn
        .intern_atom(true, b"_GTK_FRAME_EXTENTS")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, xid as u32, atom, AtomEnum::CARDINAL, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    let vals: Vec<u32> = reply.value32()?.collect();
    parse_gtk_frame_extents(&vals)
}

/// Parse a `_GTK_FRAME_EXTENTS` `CARDINAL[4]` (`[left, right, top, bottom]`) into
/// the `(left, top)` shadow inset. `None` when fewer than 4 values (property
/// absent or malformed). Split out from [`gtk_frame_extents`] so the index
/// mapping (left = `[0]`, top = `[2]`, *not* `[1]`/`[3]`) is unit-tested without
/// an X server.
fn parse_gtk_frame_extents(vals: &[u32]) -> Option<(i32, i32)> {
    if vals.len() < 4 {
        return None;
    }
    Some((vals[0] as i32, vals[2] as i32))
}

/// Additive screen-coordinate offset that turns an element's
/// `CoordType::Window` extents into true screen coordinates:
/// `screen = x11_window_origin + _GTK_FRAME_EXTENTS.(left,top) + window_xy`.
///
/// AT-SPI `CoordType::Window` coords are relative to the toolkit's *content*
/// toplevel. The content's screen position is the X11 window's root-relative
/// origin plus the GTK4 CSD shadow inset (`_GTK_FRAME_EXTENTS`). This is
/// deterministic and replaces the old frame-(0,0)-detection heuristic; it fixes
/// GTK4, whose `CoordType::Screen` collapses *every* element to (0,0) so a
/// constant offset could never separate them (GNOME/gtk a11y rework, issues
/// #1564 / #1739) — `CoordType::Window` returns the distinct per-widget offsets
/// instead.
///
/// **Gated on `_GTK_FRAME_EXTENTS` presence**: only GTK toolkits set that
/// property (for CSD), and only GTK's Screen extents are unreliable. Non-GTK
/// toolkits (Qt, etc.) have no such property *and* report correct Screen
/// extents, so we return `None` for them — callers keep the unchanged Screen
/// path and the WINDOW reconstruction can never regress a toolkit that was
/// already correct. Also returns `None` when no X11 window resolves.
fn window_to_screen_offset(pid: u32, xid: u64, title: Option<&str>) -> Option<(i32, i32)> {
    // GTK3 Screen coordinates already include the CSD inset. GTK4's broken
    // Screen provider still needs the Window reconstruction below.
    if std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .is_ok_and(|maps| maps.contains("libgtk-3.so") && !maps.contains("libgtk-4.so"))
    {
        return None;
    }
    // Resolve a usable window xid. `xid == 0` means "no hint" (get_element_bounds
    // has no window context); prefer a unique title match if supplied, else fall
    // back to this pid's first window. Guard the 0 case explicitly:
    // x11_window_origin(0) would resolve the *root* window to (0,0), not None.
    let win_xid = if xid != 0 {
        xid
    } else {
        let windows = crate::x11::list_windows(Some(pid));
        title
            .filter(|t| !t.trim().is_empty())
            .and_then(|t| windows.iter().find(|w| w.title == t).map(|w| w.xid))
            .or_else(|| windows.first().map(|w| w.xid))?
    };
    // `?` here is the GTK gate: no _GTK_FRAME_EXTENTS → non-GTK toolkit → keep
    // the legacy Screen path (which those toolkits report correctly).
    let (fl, ft) = gtk_frame_extents(win_xid)?;
    let (ox, oy) = x11_window_origin(win_xid)?;
    Some((ox + fl, oy + ft))
}

fn screen_extent_rebase(
    x11_origin: (i32, i32),
    frame: (i32, i32, i32, i32),
    top_level: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32)> {
    let (x, y, w, h) = frame;
    if w <= 0 || h <= 0 || top_level == Some(frame) {
        return None;
    }
    (x.abs() <= 2 && y.abs() <= 2).then_some((x11_origin.0 - x, x11_origin.1 - y))
}

fn rebase_renderer_window_offset(
    mut offset: (i32, i32),
    frame_origin: Option<(i32, i32)>,
) -> (i32, i32) {
    if let Some((frame_x, frame_y)) = frame_origin {
        // Chromium may expose a negative renderer-local frame origin. Rebase
        // that shape, but keep positive content insets: its descendants are
        // already relative to the content origin and subtracting the inset
        // moves first-row controls above the captured window.
        if frame_x < 0 {
            offset.0 = offset.0.saturating_sub(frame_x);
        }
        if frame_y < 0 {
            offset.1 = offset.1.saturating_sub(frame_y);
        }
    }
    offset
}

/// Screen-coordinate bounds for the exact visited sequence rendered into the
/// current snapshot. Nodes without a usable Component interface, or whose
/// extents query fails/times out, are omitted rather than borrowing another
/// live traversal's ordinal.
///
/// GTK4 caveat: GTK4's AT-SPI bridge returns `GetExtents(Screen)` as `(0,0)`
/// for every element (issue #1564 / the #1739 a11y rework), so a screen query
/// is useless. Instead we query `CoordType::Window` (which GTK4 *does* report
/// correctly, per-widget) and add a deterministic screen offset — the X11
/// window origin plus the GTK4 CSD shadow inset from `_GTK_FRAME_EXTENTS` (see
/// [`window_to_screen_offset`]). For GTK3/Qt the inset is absent, so the
/// offset is just the X11 origin and the result matches the old screen path.
///
/// Returns `(element_index, x, y, width, height)` tuples.
async fn element_bounds_for_visited(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    deadline: tokio::time::Instant,
    out: &mut Vec<(usize, i32, i32, u32, u32)>,
) -> bool {
    if tokio::time::Instant::now() >= deadline {
        return false;
    }
    // Query WINDOW-relative extents and add a deterministic screen offset
    // (X11 window origin + GTK4 CSD inset). This fixes GTK4 — whose
    // CoordType::Screen reports every element at (0,0) — by using the
    // distinct per-widget WINDOW coords instead. When no X11
    // window resolves, `offset` is None and we keep the legacy Screen path
    // so non-X11 behaviour is unchanged.
    let window_title = visited.iter().find_map(|node| {
        matches!(
            node.role.to_ascii_lowercase().as_str(),
            "frame" | "window" | "dialog" | "alert" | "file chooser"
        )
        .then_some(node.name.as_str())
    });
    let offset = window_to_screen_offset(pid, xid, window_title);
    let coord = if offset.is_some() {
        CoordType::Window
    } else {
        CoordType::Screen
    };
    // Chromium on X11 labels its component extents as Screen while
    // returning coordinates relative to the renderer frame. Rebase
    // those values by comparing the top-level accessible frame with
    // the actual X11 window origin. Correct screen-coordinate providers
    // produce a zero delta; Chromium's local (0,0) frame produces the
    // required window-origin delta. GTK's explicit Window-coordinate
    // path above remains authoritative when available.
    let screen_rebase = if offset.is_none() && xid != 0 {
        let x11_origin = x11_window_origin(xid);
        let frame = visited.iter().find(|node| {
            node.has_component
                && matches!(
                    node.role.to_ascii_lowercase().as_str(),
                    "frame" | "window" | "dialog" | "alert" | "file chooser"
                )
        });
        if let (Some(origin), Some(frame)) = (x11_origin, frame) {
            let accessible_origin = match call(frame.acc.proxies()).await {
                Some(Ok(proxies)) => match call(proxies.component()).await {
                    Some(Ok(component)) => {
                        match call(component.get_extents(CoordType::Screen)).await {
                            Some(Ok(extents)) => Some(extents),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            accessible_origin.and_then(|frame_origin| {
                let top_level = (frame_origin.0.abs() <= 2 && frame_origin.1.abs() <= 2)
                    .then(|| x11_top_level_geometry(xid))
                    .flatten();
                screen_extent_rebase(origin, frame_origin, top_level)
            })
        } else {
            None
        }
    } else {
        None
    };
    // Renderer bridges can expose Window coordinates relative to an internal
    // frame whose origin is not (0,0) (Chromium commonly reports a negative
    // title-bar offset). Normalize that frame to the compositor window origin
    // before adding the screen offset. Native GTK reports (0,0), so this is a
    // no-op there.
    let window_frame_origin = if offset.is_some() {
        let frame = visited.iter().find(|node| {
            node.has_component
                && matches!(
                    node.role.to_ascii_lowercase().as_str(),
                    "frame" | "window" | "dialog" | "alert" | "file chooser"
                )
        });
        if let Some(frame) = frame {
            match call(frame.acc.proxies()).await {
                Some(Ok(proxies)) => match call(proxies.component()).await {
                    Some(Ok(component)) => {
                        match call(component.get_extents(CoordType::Window)).await {
                            Some(Ok((x, y, _, _))) => Some((x, y)),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            }
        } else {
            None
        }
    } else {
        None
    };
    let (offset_x, offset_y) = rebase_renderer_window_offset(
        offset.or(screen_rebase).unwrap_or((0, 0)),
        window_frame_origin,
    );
    if let Some((ox, oy)) = offset {
        dlog!("element bounds: WINDOW coords + screen offset ({ox},{oy})");
    } else if let Some((ox, oy)) = screen_rebase {
        dlog!("element bounds: SCREEN coords + X11 frame rebase ({ox},{oy})");
    }

    let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
    for (idx, node) in action_nodes.iter().enumerate() {
        if tokio::time::Instant::now() >= deadline {
            dlog!(
                "snapshot bounds: budget exhausted at node {idx}; returning {} bound(s)",
                out.len()
            );
            return false;
        }
        if !node.has_component {
            continue;
        }
        let proxies = match call(node.acc.proxies()).await {
            Some(Ok(p)) => p,
            _ => continue,
        };
        let comp = match call(proxies.component()).await {
            Some(Ok(c)) => c,
            _ => continue,
        };
        if let Some(Ok((x, y, w, h))) = call(comp.get_extents(coord)).await {
            // Unrealized widgets (e.g. items inside closed menus/popovers)
            // report GetExtents as the i32::MIN sentinel and/or a degenerate
            // 0x0 / 1x1 size. Emitting those poisons downstream consumers
            // (overlay renderers, click targeting), so keep only elements
            // with plausible on-screen geometry. (Validate the raw extents,
            // before applying the screen offset, so the sentinel check still
            // catches unrealized widgets.)
            if x == i32::MIN || y == i32::MIN || x < -16384 || y < -16384 || w <= 1 || h <= 1 {
                continue;
            }
            out.push((idx, x + offset_x, y + offset_y, w as u32, h as u32));
        }
    }
    true
}

#[cfg(test)]
mod frame_correlation_tests {
    use super::{correlate_frame_by_title, correlate_frame_to_window, FRAME_MATCH_TOLERANCE_PX};
    use crate::x11::WindowInfo;

    fn window(x: i32, y: i32, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            xid: 4242,
            pid: Some(99),
            app_name: "Google-chrome".to_owned(),
            title: "Cua - Google Chrome".to_owned(),
            is_on_screen: true,
            minimized: false,
            z_index: Some(3),
            x,
            y,
            width,
            height,
        }
    }

    /// The configuration that made the existing-profile route unreachable: one
    /// browser process publishing three windows.
    #[test]
    fn picks_the_frame_matching_the_named_window_among_siblings() {
        let candidates = [
            (0usize, (144, 51, 1244, 953)),
            (1, (438, 80, 1050, 953)),
            (2, (550, 225, 500, 584)),
        ];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(550, 225, 500, 584)),
            Some(2)
        );
    }

    /// Server-side decorations shift a frame's reported origin; a small offset
    /// must still resolve rather than fall back to an application-wide walk.
    #[test]
    fn tolerates_decoration_offsets() {
        let candidates = [(0usize, (440, 108, 1050, 925)), (1, (144, 51, 1244, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(0)
        );
    }

    /// Two windows of the same geometry cannot be told apart this way, and the
    /// caller needs a refusal rather than a coin flip.
    #[test]
    fn refuses_when_two_frames_are_equally_plausible() {
        let candidates = [(0usize, (438, 80, 1050, 953)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }

    #[test]
    fn refuses_when_no_frame_is_close_enough() {
        let candidates = [(0usize, (0, 0, 200, 200))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }

    #[test]
    fn refuses_when_the_application_publishes_no_frame_extents() {
        assert_eq!(
            correlate_frame_to_window(&[], &window(438, 80, 1050, 953)),
            None
        );
    }

    /// Zero-area extents are what a frame reports before it has been mapped;
    /// they must never be treated as a match for a real window.
    #[test]
    fn ignores_frames_without_usable_extents() {
        let candidates = [(0usize, (0, 0, 0, 0)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
    }

    /// Being the only candidate is not evidence of correspondence. (The walk
    /// does short-circuit a genuinely single-top-level application before it
    /// reaches this function — see `resolve_window_frame`.)
    #[test]
    fn a_sole_candidate_still_has_to_be_close_enough() {
        let far_away = i32::try_from(FRAME_MATCH_TOLERANCE_PX).unwrap() + 500;
        let candidates = [(0usize, (far_away, far_away, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }

    #[test]
    fn gtk4_titles_require_uniqueness_in_both_window_lists() {
        let mut first = window(560, 80, 482, 302);
        first.title = "GTK4 A".into();
        let mut second = window(620, 450, 482, 302);
        second.xid += 1;
        second.title = "GTK4 B".into();
        let candidates = [(3, "GTK4 A".into()), (7, "GTK4 B".into())];
        let windows = [first.clone(), second.clone()];
        assert_eq!(
            correlate_frame_by_title(&candidates, &windows, &first),
            Some(3)
        );
        assert_eq!(
            correlate_frame_by_title(&candidates, &windows, &second),
            Some(7)
        );
        second.title = first.title.clone();
        assert_eq!(
            correlate_frame_by_title(&candidates, &[first.clone(), second], &first),
            None
        );
        assert_eq!(
            correlate_frame_by_title(
                &[(3, "GTK4 A".into()), (7, "GTK4 A".into())],
                &windows,
                &first
            ),
            None
        );
        assert_eq!(
            correlate_frame_by_title(&[(3, "other".into())], &windows, &first),
            None
        );
        first.title.clear();
        assert_eq!(
            correlate_frame_by_title(&[(3, String::new())], &[first.clone()], &first),
            None
        );
    }
}

#[cfg(test)]
mod coord_tests {
    use super::parse_gtk_frame_extents;
    use super::{
        activation_index, before_snapshot_deadline, hidden_native_menu, is_activation_action,
        is_enabled_state, is_indexable_capabilities, is_passive_role, is_web_process_bus,
        rebase_renderer_window_offset, screen_extent_rebase, select_click_target,
        ApplicationSelection,
    };
    use atspi::{State, StateSet};
    use std::time::Duration;

    #[test]
    #[ignore = "requires isolated GTK popup fixture and CUA_ATSPI_POPUP_PID/XID"]
    fn live_popup_identity_resolves_only_in_the_named_frame() {
        let pid = std::env::var("CUA_ATSPI_POPUP_PID")
            .unwrap()
            .parse()
            .unwrap();
        let xid = std::env::var("CUA_ATSPI_POPUP_XID")
            .unwrap()
            .parse()
            .unwrap();
        let identity = super::bounded(
            async {
                let conn = super::shared_connection().await?;
                let (mut visited, frame, _) =
                    super::collect_visited_bounded(&conn, pid, xid, None, None)
                        .await?
                        .expect("fixture application");
                let frame = frame.expect("fixture window correlation");
                let identity = visited
                    .iter()
                    .find(|node| node.name == "Beta" && node.frame_ordinal == frame)
                    .and_then(|node| node.identity.clone())
                    .expect("observed Beta identity");
                let duplicates = visited
                    .iter()
                    .filter(|node| node.identity.as_ref() == Some(&identity))
                    .count();
                assert!(
                    duplicates >= 2,
                    "fixture must expose the duplicate popup object"
                );
                assert!(super::select_indexable_target(&visited, 0, Some(&identity)).is_err());
                let target = super::select_indexable_target_in_frame(
                    &visited,
                    0,
                    Some(&identity),
                    Some(frame),
                )?;
                assert_eq!(target.frame_ordinal, frame);
                assert_eq!(target.name, "Beta");
                for (index, node) in visited
                    .iter()
                    .filter(|node| super::is_indexable(node))
                    .enumerate()
                {
                    let legacy = super::select_indexable_target_in_frame(
                        &visited,
                        index,
                        None,
                        Some(frame),
                    )?;
                    assert!(
                        std::ptr::eq(node, legacy),
                        "legacy indices remain application-wide"
                    );
                }
                // A second occurrence within the chosen frame must still fail closed.
                for node in &mut visited {
                    if node.identity.as_ref() == Some(&identity) {
                        node.frame_ordinal = frame;
                    }
                }
                assert!(super::select_indexable_target_in_frame(
                    &visited,
                    0,
                    Some(&identity),
                    Some(frame),
                )
                .is_err());
                Ok(identity)
            },
            || Err(anyhow::anyhow!("fixture walk timed out")),
        )
        .unwrap();
        let (_, _, width, height) =
            super::get_element_bounds_in_window(pid, 0, xid, Some(identity.clone())).unwrap();
        assert!(width > 0 && height > 0);
        assert!(super::get_element_bounds_in_window(pid, 0, 1, Some(identity)).is_err());
    }

    #[test]
    fn closed_native_menu_commands_wait_until_the_menu_is_open() {
        let closed: StateSet = [State::Enabled, State::Visible].into_iter().collect();
        for role in ["menu", "menu item", "check menu item", "radio menu item"] {
            assert!(hidden_native_menu(role, Some(&closed), false));
            for active in [
                State::Showing,
                State::Focused,
                State::Selected,
                State::Expanded,
            ] {
                let mut open = closed;
                open.insert(active);
                assert!(!hidden_native_menu(role, Some(&open), false));
            }
        }
    }

    #[test]
    fn menu_pruning_preserves_web_content_other_roles_and_unknown_visibility() {
        let hidden: StateSet = [State::Visible].into_iter().collect();
        assert!(!hidden_native_menu("menu", Some(&hidden), true));
        assert!(!hidden_native_menu("menu item", None, false));
        for role in ["menu bar", "frame", "panel", "table", "push button", "text"] {
            assert!(!hidden_native_menu(role, Some(&hidden), false));
        }
    }

    #[test]
    fn duplicate_pid_prefers_populated_application_after_empty_registration() {
        let target_pid = 4242;
        let candidates = [
            (Some(9000), "other-process", true),
            (Some(target_pid), "empty-root", false),
            (Some(target_pid), "live-tree", true),
        ];
        let mut selection = ApplicationSelection::new(target_pid);
        for (pid, app, has_children) in candidates {
            if selection.matches_pid(pid) {
                selection.consider_matching(app, has_children);
            }
        }

        assert_eq!(selection.into_selected(), Ok(Some("live-tree")));
    }

    #[test]
    fn foreign_empty_application_before_target_is_ignored() {
        let target_pid = 4242;
        let candidates = [
            (Some(9000), "foreign-empty", false),
            (Some(target_pid), "target-live-tree", true),
        ];
        let mut selection = ApplicationSelection::new(target_pid);

        for (pid, app, has_children) in candidates {
            if selection.matches_pid(pid) {
                selection.consider_matching(app, has_children);
            }
        }

        assert_eq!(selection.into_selected(), Ok(Some("target-live-tree")));
    }

    #[test]
    fn childless_exact_pid_application_remains_the_fallback() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-empty", false);
        selection.consider_matching("second-empty", false);

        assert_eq!(selection.into_selected(), Ok(Some("first-empty")));
    }

    #[test]
    fn multiple_populated_exact_pid_applications_are_ambiguous() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-live-tree", true);
        selection.consider_matching("second-live-tree", true);

        assert_eq!(selection.into_selected(), Err(2));
    }

    #[tokio::test(start_paused = true)]
    async fn one_absolute_deadline_spans_traversal_and_bounds() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect("traversal should fit the shared budget");
        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect_err("bounds must receive only the traversal's remaining budget");

        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    #[test]
    fn operable_nodes_are_addressable() {
        assert!(is_indexable_capabilities(
            "entry",
            false,
            true,
            false,
            false,
            true,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "button",
            true,
            false,
            false,
            false,
            false,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "slider",
            false,
            false,
            true,
            false,
            true,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "list item",
            false,
            false,
            false,
            true,
            true,
            Some(true)
        ));
        assert!(!is_indexable_capabilities(
            "label",
            false,
            false,
            false,
            false,
            true,
            Some(true)
        ));
        assert!(!is_indexable_capabilities(
            "button",
            true,
            false,
            false,
            false,
            true,
            Some(false)
        ));
        assert!(!is_indexable_capabilities(
            "button", true, false, false, false, true, None
        ));
        assert!(!is_indexable_capabilities(
            "label",
            true,
            false,
            false,
            false,
            true,
            Some(true)
        ));
    }

    #[test]
    fn gtk_state_sets_establish_operability_from_enabled_or_sensitive() {
        assert!(is_enabled_state(&StateSet::new(State::Enabled)));
        assert!(is_enabled_state(&StateSet::new(State::Sensitive)));
        assert!(is_enabled_state(&StateSet::new(
            State::Enabled | State::Sensitive
        )));
        assert!(!is_enabled_state(&StateSet::empty()));
    }

    #[test]
    fn enabled_component_backed_buttons_are_pixel_addressable() {
        for role in ["button", "push button", " Button "] {
            assert!(is_indexable_capabilities(
                role,
                false,
                false,
                false,
                false,
                true,
                Some(true)
            ));
        }
    }

    #[test]
    fn component_role_fallback_rejects_unverified_or_passive_nodes() {
        for enabled in [None, Some(false)] {
            assert!(!is_indexable_capabilities(
                "button", false, false, false, false, true, enabled
            ));
        }
        assert!(!is_indexable_capabilities(
            "button",
            false,
            false,
            false,
            false,
            false,
            Some(true)
        ));
        for role in ["label", "application", "panel", "frame", "window"] {
            assert!(!is_indexable_capabilities(
                role,
                false,
                false,
                false,
                false,
                true,
                Some(true)
            ));
        }
    }

    #[test]
    fn screen_extents_are_rebased_from_accessible_frame_to_x11_origin() {
        assert_eq!(
            screen_extent_rebase((604, 80), (0, 0, 800, 600), None),
            Some((604, 80))
        );
        assert_eq!(
            screen_extent_rebase((604, 100), (604, 80, 800, 600), None),
            None
        );
        assert_eq!(
            screen_extent_rebase((604, 80), (604, 80, 800, 600), None),
            None
        );
    }

    #[test]
    fn corner_screen_frames_keep_their_coordinates_but_renderer_frames_are_rebased() {
        assert_eq!(
            screen_extent_rebase((1, 16), (0, 0, 422, 301), Some((0, 0, 422, 301))),
            None
        );
        assert_eq!(
            screen_extent_rebase((5, 29), (0, 0, 640, 480), Some((0, 0, 650, 514))),
            Some((5, 29))
        );
        assert_eq!(
            screen_extent_rebase((5, 29), (0, 0, 640, 480), None),
            Some((5, 29))
        );
        assert_eq!(screen_extent_rebase((5, 29), (0, 0, 0, 0), None), None);
    }

    #[test]
    fn renderer_window_offset_only_rebases_negative_frame_origins() {
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((-8, -29))),
            (108, 79)
        );
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((0, 29))),
            (100, 50)
        );
    }

    #[test]
    fn webkit_web_process_bus_marks_roleless_document_subtrees() {
        assert!(is_web_process_bus("org.webkitgtk.WebProcess.1234"));
        assert!(is_web_process_bus("org.example.WebProcess"));
        assert!(!is_web_process_bus(":1.42"));
    }

    #[test]
    fn click_target_prefers_button_over_its_inner_label() {
        // The exact live GTK4 gnome-calculator case this fixes: button "7"
        // (idx 6, role 'button', 82,331 64x44) wraps a slightly smaller inner
        // label (idx 7, role 'label', 82,331 56x40). A click at the shared
        // center must actuate the BUTTON (idx 6) — area alone would pick the
        // smaller inert label (idx 7) → silent no-op "false success".
        let frames = vec![
            (6usize, 82, 331, 64, 44, false), // button "7"
            (7usize, 82, 331, 56, 40, true),  // inner label "7"
        ];
        assert_eq!(select_click_target(&frames, 114, 353), Some(6));
    }

    #[test]
    fn click_target_smallest_active_over_enclosing_panel() {
        let frames = vec![
            (0usize, 0, 0, 400, 600, false),   // panel
            (3usize, 80, 320, 64, 44, false),  // button "7"
            (5usize, 150, 320, 64, 44, false), // button "8"
        ];
        assert_eq!(select_click_target(&frames, 100, 340), Some(3));
        assert_eq!(select_click_target(&frames, 180, 340), Some(5));
    }

    #[test]
    fn click_target_falls_back_to_label_when_no_actuator_covers() {
        // A lone clickable label (no button covers the point) is still a valid
        // last-resort target — don't drop the click entirely.
        let frames = vec![(9usize, 10, 10, 30, 20, true)];
        assert_eq!(select_click_target(&frames, 20, 15), Some(9));
    }

    #[test]
    fn click_target_edges_exclusive_and_misses_return_none() {
        let frames = vec![(7usize, 10, 10, 20, 20, false)];
        assert_eq!(select_click_target(&frames, 10, 10), Some(7)); // top-left inclusive
        assert_eq!(select_click_target(&frames, 29, 29), Some(7)); // inside
        assert_eq!(select_click_target(&frames, 30, 20), None); // right edge exclusive
        assert_eq!(select_click_target(&frames, 20, 30), None); // bottom edge exclusive
        assert_eq!(select_click_target(&frames, 5, 5), None); // outside
        assert_eq!(select_click_target(&[], 0, 0), None); // no frames
    }

    #[test]
    fn passive_roles_classified() {
        assert!(is_passive_role("label"));
        assert!(is_passive_role("static text"));
        assert!(!is_passive_role("button"));
        assert!(!is_passive_role("push button"));
        assert!(!is_passive_role("text box")); // editable display is a real target
    }

    #[test]
    fn frame_extents_maps_left_and_top_not_right_or_bottom() {
        // _GTK_FRAME_EXTENTS = [left, right, top, bottom]; we need (left, top).
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55, 67]), Some((61, 55)));
        // Asymmetric values prove we don't accidentally read right([1])/bottom([3]).
        assert_eq!(parse_gtk_frame_extents(&[10, 20, 30, 40]), Some((10, 30)));
        // Maximized GTK4 window: zero inset, but property present.
        assert_eq!(parse_gtk_frame_extents(&[0, 0, 0, 0]), Some((0, 0)));
    }

    #[test]
    fn frame_extents_absent_or_short_is_none() {
        assert_eq!(parse_gtk_frame_extents(&[]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55]), None);
    }

    #[test]
    fn screen_reconstruction_matches_live_gnome_calculator() {
        // Regression anchor for the whole GTK4 fix, from a live-verified capture:
        // gnome-calculator button "7" = x11_window_origin (55,27)
        //   + _GTK_FRAME_EXTENTS inset (61,55) + atspi WINDOW coords (16,293)
        //   = screen (132,375).
        let (fl, ft) = parse_gtk_frame_extents(&[61, 61, 55, 67]).unwrap();
        let origin = (55, 27); // x11_window_origin
        let window = (16, 293); // atspi CoordType::Window
        let offset = (origin.0 + fl, origin.1 + ft); // window_to_screen_offset
        let screen = (offset.0 + window.0, offset.1 + window.1);
        assert_eq!(screen, (132, 375));
    }

    #[test]
    fn plain_activation_names_are_recognised() {
        for name in [
            "click",
            "activate",
            "press",
            "Toggle",
            "do default",
            "do-default",
        ] {
            assert!(is_activation_action(name), "{name} should activate");
        }
    }

    #[test]
    fn gtk4_namespaced_editing_actions_are_not_activations() {
        // Live capture from gnome-text-editor's GTK4 text view. `do_action(0)`
        // here deletes a line of the user's document.
        for name in [
            "buffer.delete-line",
            "buffer.select-line",
            "clipboard.copy",
            "clipboard.cut",
            "selection.delete",
            "text.clear",
            "menu.popup",
        ] {
            assert!(!is_activation_action(name), "{name} must not activate");
        }
    }

    #[test]
    fn a_text_view_action_list_has_no_activation_index() {
        let text_view: Vec<String> = [
            "buffer.delete-line",
            "buffer.select-line",
            "misc.insert-emoji",
            "clipboard.copy",
            "selection.select-all",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(activation_index("text", &text_view), None);
    }

    #[test]
    fn chromium_action_names_stay_activatable() {
        // Chromium accessibility capture. These elements were
        // actuable before this change and must remain so; only
        // `showContextMenu` is not an activation.
        assert!(is_activation_action("activate")); // entry
        assert!(is_activation_action("press")); // button
        assert!(is_activation_action("clickAncestor")); // static in web content
        assert!(!is_activation_action("showContextMenu"));
        let entry = vec!["activate".to_owned(), "showContextMenu".to_owned()];
        let statisch = vec!["clickAncestor".to_owned(), "showContextMenu".to_owned()];
        assert_eq!(activation_index("entry", &entry), Some(0));
        assert_eq!(activation_index("static", &statisch), Some(0));
    }

    #[test]
    fn chromium_checkbox_verbs_are_role_gated() {
        let check = vec!["check".to_owned(), "showContextMenu".to_owned()];
        let uncheck = vec!["uncheck".to_owned(), "showContextMenu".to_owned()];

        assert_eq!(activation_index("check box", &check), Some(0));
        assert_eq!(activation_index("checkbox", &uncheck), Some(0));
        assert_eq!(activation_index("text", &check), None);
        assert_eq!(activation_index("entry", &uncheck), None);
        assert!(!is_activation_action("check"));
        assert!(!is_activation_action("uncheck"));
    }

    #[test]
    fn a_button_activates_on_its_click_action() {
        let button = vec!["click".to_owned()];
        assert_eq!(activation_index("button", &button), Some(0));
        // Position is not meaning: the activation may sit anywhere.
        let mixed = vec!["clipboard.copy".to_owned(), "activate".to_owned()];
        assert_eq!(activation_index("button", &mixed), Some(1));
        // Failed action-name lookups are retained as empty placeholders so
        // the selected vector position is still the original AT-SPI index.
        let sparse = vec![
            String::new(),
            "buffer.delete-line".to_owned(),
            "activate".to_owned(),
        ];
        assert_eq!(activation_index("button", &sparse), Some(2));
    }

    #[test]
    fn stale_atspi_error_detection_matches_typed_and_dbus_errors() {
        let typed: anyhow::Error = super::StaleAtspiElement("gone".into()).into();
        assert!(super::is_stale_atspi_error(&typed));
        let wrapped = typed.context("while clicking element");
        assert!(super::is_stale_atspi_error(&wrapped));

        for msg in [
            "org.freedesktop.DBus.Error.UnknownObject: No such object",
            "org.freedesktop.DBus.Error.UnknownInterface: Interface missing",
            "org.freedesktop.DBus.Error.ServiceUnknown: The name :1.42 was not provided",
        ] {
            let err = anyhow::anyhow!("{msg}");
            assert!(super::is_stale_atspi_error(&err), "expected stale: {msg}");
        }

        assert!(!super::is_stale_atspi_error(&anyhow::anyhow!(
            "doAction returned false"
        )));
    }

    #[test]
    fn parse_toggle_bool_accepts_standard_truthy_and_falsy_strings() {
        for truthy in ["true", "TRUE", "1", "on", "yes", "checked"] {
            assert_eq!(super::parse_toggle_bool(truthy), Some(true));
        }
        for falsy in ["false", "FALSE", "0", "off", "no", "unchecked"] {
            assert_eq!(super::parse_toggle_bool(falsy), Some(false));
        }
        assert_eq!(super::parse_toggle_bool("maybe"), None);
    }

    #[test]
    fn find_unique_char_range_uses_unicode_char_offsets_and_rejects_ambiguous() {
        // Multi-byte UTF-8 prefix ("héllo ") has 6 chars (7 bytes) before "world".
        assert_eq!(
            super::find_unique_char_range("héllo world!", "world").unwrap(),
            (6, 11)
        );
        // CJK characters count as 1 char each (3 bytes each).
        assert_eq!(
            super::find_unique_char_range("前缀目标后缀", "目标").unwrap(),
            (2, 4)
        );
        assert!(super::find_unique_char_range("alpha beta", "gamma").is_err());
        assert!(super::find_unique_char_range("foo bar foo", "foo").is_err());
        assert!(super::find_unique_char_range("anything", "").is_err());
    }

    #[test]
    fn bounds_center_in_window_validates_live_extents() {
        let win = Some((100, 100, 800, 600));
        assert!(super::bounds_center_in_window((200, 200, 50, 30), win));
        assert!(!super::bounds_center_in_window((200, 900, 50, 30), win));
        assert!(!super::bounds_center_in_window((i32::MIN, 0, 50, 30), win));
        assert!(!super::bounds_center_in_window((200, 200, 0, 30), win));
        assert!(super::bounds_center_in_window((200, 200, 50, 30), None));
    }

    #[test]
    fn text_interface_policy_skips_hypertext_containers_but_keeps_leaf_and_editable() {
        assert!(!super::should_read_text_interface("panel", true, false, 3));
        assert!(!super::should_read_text_interface("section", true, false, 1));
        assert!(!super::should_read_text_interface("frame", true, false, 2));
        assert!(!super::should_read_text_interface("landmark", true, false, 4));
        // Leaf containers (no children) and editable containers still read Text.
        assert!(super::should_read_text_interface("section", true, false, 0));
        assert!(super::should_read_text_interface("panel", true, true, 3));
        assert!(super::should_read_text_interface("entry", true, true, 0));
        assert!(super::should_read_text_interface("push button", true, false, 1));
        assert!(super::should_read_text_interface("label", true, false, 0));
        assert!(!super::should_read_text_interface("password text", true, true, 0));
    }

    #[test]
    fn embedded_object_placeholder_stripping_and_spacing_dedup() {
        assert_eq!(super::strip_embedded_object_placeholders("\u{FFFC}\u{FFFC}"), "");
        assert_eq!(
            super::strip_embedded_object_placeholders(" \u{FFFC}Status\u{FFFC} "),
            "Status"
        );
        assert!(super::same_non_whitespace_text("Search (Ctrl+F)", "Search(Ctrl+F)"));
        assert!(super::same_non_whitespace_text("AI 搜索或提问", "AI搜索或提问"));
        assert!(!super::same_non_whitespace_text("Save", "Cancel"));
    }
}
