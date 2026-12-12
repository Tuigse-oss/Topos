//! The state behind the window, with no window system in it: the scan on
//! screen, where the map is zoomed, the selection, the settings, and the
//! background work (scans and Recycle Bin moves) on worker threads.
//!
//! The shell turns input into calls here, polls [`Session::poll`] while
//! [`Session::busy`], and draws what it reads back. Nothing here blocks the
//! caller: scans, deletes, and the [`cache`] run on their own threads, and
//! large trees are freed off the caller's thread too.
//!
//! While a drive is rescanned, its last scan (from the cache at start, or
//! the map already on screen on Reload) stays on screen marked as old;
//! deletes wait for the fresh scan, and the zoom and selection carry over
//! to it by name.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cache::{self, Header};
use crate::format::{self, exact_bytes, group_digits, pretty_bytes};
use crate::scanner::{self, DriveInfo, ScanError, ScanProgress, ScanResult, ScanStats};
use crate::tree::{self, NodeRef, Tree};
use crate::view::{self, Frame, View, ViewKey};

pub use crate::settings::Settings;

/// The scan on screen.
#[derive(Debug)]
pub struct Scanned {
    /// Where the scan started; index paths are relative to it.
    pub root: PathBuf,
    /// Shared only while the cache writer saves it; edits wait for that.
    pub tree: Arc<Tree>,
    pub stats: ScanStats,
    /// When the scan finished, in seconds since the Unix epoch.
    pub scanned_at: i64,
}

/// What the cache reader sends: the header first (for progress), then the
/// tree.
enum Cached {
    Header(Header),
    Tree(Header, Tree, Duration),
}

/// Stack for the threads that walk a tree recursively (the cache's reader
/// and writer), as for the scan.
const TREE_STACK_BYTES: usize = 8 * 1024 * 1024;

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_secs()).ok())
        .unwrap_or(0)
}

/// Canonical NTFS-case-equivalent key for mount-tracking maps so differently
/// cased spellings of the same folder mount (e.g. `C:\École\` and `C:\école\`)
/// always share a single slot across discovery, removal, serial, and freshness
/// maps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MountKey(String);

impl MountKey {
    fn new(mount: &str) -> Self {
        Self(mount.chars().map(ntfs_upcase).collect())
    }
}

/// Volume identity captured when a scan starts, binding that map and any
/// Recycle Bin delete requested from it to the exact OS volume scanned.
#[derive(Clone)]
struct ScannedVolume {
    mount: String,
    volume_id: u32,
    probed_at: Instant,
}

/// A running scan: its worker reports once, through `rx`.
struct ScanJob {
    root: PathBuf,
    progress: Arc<ScanProgress>,
    rx: Receiver<(Result<ScanResult, ScanError>, Option<ScannedVolume>)>,
    started: Instant,
    /// Set if successive probes observe a confirmed serial transition on this
    /// scan's mount at or after `started`, so an identity-less scan that spans
    /// a media replacement is rejected on completion.
    serial_changed_mount: Option<String>,
}

/// A move to the Recycle Bin on a worker thread (large folders take a
/// while). Its result applies only to the scan it was asked on.
struct TrashJob {
    node_path: Vec<usize>,
    fs_path: PathBuf,
    generation: u64,
    rx: Receiver<Result<(), String>>,
    /// The worker's answer, kept while the tree is still being saved.
    outcome: Option<Result<(), String>>,
}

/// Outcome of probing a single mounted volume's capacity and free space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountProbeResult {
    /// Storage query succeeded with a valid measurement and an optional OS
    /// volume identity (such as the Windows volume serial number) used to
    /// detect media replacement on the same mount point.
    Available {
        drive: DriveInfo,
        volume_id: Option<u32>,
    },
    /// The volume has no media or is no longer mounted (for example, an
    /// ejected SD card in a reader that retains its drive letter).
    Unavailable,
    /// Transient or permission failure; preserve any previously known reading.
    Failed,
}

type MountProbe = Arc<dyn Fn(&str) -> MountProbeResult + Send + Sync>;
type MountDiscover = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;
type SupplementalMounts = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
type VolumeIdentity = Arc<dyn Fn(&Path) -> Option<(String, u32)> + Send + Sync>;

struct AllDrivesSample {
    started_at: Instant,
    finished_at: Instant,
    drives: Vec<DriveInfo>,
}

struct SupplementalMountsSample {
    started_at: Instant,
    mounts: Vec<String>,
}

#[derive(Clone)]
struct MountRequest {
    mount: String,
    /// When `true`, apply exact bytes; when `false` (periodic idle check),
    /// commit only visible changes.
    exact: bool,
    /// When `true` (full refresh discovery), insert newly discovered mounts
    /// once their storage probe succeeds.
    allow_insert: bool,
}

struct MountResult {
    worker_id: u64,
    mount: String,
    started_at: Instant,
    finished_at: Instant,
    exact: bool,
    allow_insert: bool,
    outcome: MountProbeResult,
}

struct MountSlot {
    id: u64,
    mount: String,
    tx: Sender<MountRequest>,
    in_flight: bool,
    queued: Option<MountRequest>,
}

/// Bounded pool of per-mount storage probe workers sharing one result channel.
/// Steady state keeps one idle worker; extra workers are spawned (up to
/// `MAX_MOUNT_WORKERS`) for parallel full refreshes or when switching away from
/// a stalled drive, and reaped once idle.
struct MountPool {
    probe: MountProbe,
    res_tx: Sender<MountResult>,
    res_rx: Receiver<MountResult>,
    slots: Vec<MountSlot>,
    /// Requests waiting for any healthy worker slot when all `MAX_MOUNT_WORKERS`
    /// slots are currently busy with other mounts.
    pending: Vec<MountRequest>,
    next_id: u64,
}

impl MountPool {
    fn new(probe: MountProbe) -> Self {
        let (res_tx, res_rx) = mpsc::channel();
        Self {
            probe,
            res_tx,
            res_rx,
            slots: Vec::new(),
            pending: Vec::new(),
            next_id: 1,
        }
    }

    fn is_busy(&self) -> bool {
        !self.pending.is_empty() || self.slots.iter().any(|slot| slot.in_flight)
    }

    fn coalesce_req(existing: MountRequest, next: MountRequest) -> MountRequest {
        MountRequest {
            mount: next.mount,
            exact: existing.exact || next.exact,
            allow_insert: existing.allow_insert || next.allow_insert,
        }
    }

    fn enqueue(&mut self, mut req: MountRequest) -> bool {
        if let Some(pos) = self
            .slots
            .iter()
            .position(|slot| mounts_equal(&slot.mount, &req.mount))
        {
            if !self.slots[pos].in_flight {
                match self.slots[pos].tx.send(req) {
                    Ok(()) => {
                        self.slots[pos].in_flight = true;
                        return true;
                    }
                    Err(mpsc::SendError(returned)) => {
                        req = returned;
                        self.slots.swap_remove(pos);
                    }
                }
            } else {
                let merged = match self.slots[pos].queued.take() {
                    Some(prev) => Self::coalesce_req(prev, req),
                    None => req,
                };
                self.slots[pos].queued = Some(merged);
                return true;
            }
        }
        if let Some(pos) = self.slots.iter().position(|slot| !slot.in_flight) {
            let mount = req.mount.clone();
            match self.slots[pos].tx.send(req) {
                Ok(()) => {
                    self.slots[pos].mount = mount;
                    self.slots[pos].in_flight = true;
                    return true;
                }
                Err(mpsc::SendError(returned)) => {
                    req = returned;
                    self.slots.swap_remove(pos);
                }
            }
        }
        if self.slots.len() < MAX_MOUNT_WORKERS {
            let Some(slot) = self.spawn_slot(req) else {
                return false;
            };
            self.slots.push(slot);
            return true;
        }
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|item| mounts_equal(&item.mount, &req.mount))
        {
            *existing = Self::coalesce_req(existing.clone(), req);
        } else {
            self.pending.push(req);
        }
        true
    }

    fn spawn_slot(&mut self, first: MountRequest) -> Option<MountSlot> {
        let id = self.next_id;
        self.next_id += 1;
        let (req_tx, req_rx) = mpsc::channel::<MountRequest>();
        let res_tx = self.res_tx.clone();
        let probe = Arc::clone(&self.probe);
        thread::Builder::new()
            .name(String::from("topos-drive-space"))
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let started_at = Instant::now();
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        probe(&req.mount)
                    }))
                    .unwrap_or(MountProbeResult::Failed);
                    let finished_at = Instant::now();
                    let result = MountResult {
                        worker_id: id,
                        mount: req.mount,
                        started_at,
                        finished_at,
                        exact: req.exact,
                        allow_insert: req.allow_insert,
                        outcome,
                    };
                    if res_tx.send(result).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        let mount = first.mount.clone();
        req_tx.send(first).ok()?;
        Some(MountSlot {
            id,
            mount,
            tx: req_tx,
            in_flight: true,
            queued: None,
        })
    }

    fn finish_slot(&mut self, worker_id: u64) {
        let Some(pos) = self.slots.iter().position(|slot| slot.id == worker_id) else {
            return;
        };
        self.slots[pos].in_flight = false;
        let next = self.slots[pos].queued.take().or_else(|| {
            if self.pending.is_empty() {
                None
            } else {
                Some(self.pending.remove(0))
            }
        });
        if let Some(req) = next {
            let mount = req.mount.clone();
            if self.slots[pos].tx.send(req).is_ok() {
                self.slots[pos].mount = mount;
                self.slots[pos].in_flight = true;
            } else {
                self.slots.swap_remove(pos);
            }
        }
        self.reap_extra_idle();
    }

    fn reap_extra_idle(&mut self) {
        let mut idx = 0;
        let mut kept_idle = false;
        while idx < self.slots.len() {
            if !self.slots[idx].in_flight {
                if kept_idle {
                    self.slots.swap_remove(idx);
                    continue;
                }
                kept_idle = true;
            }
            idx += 1;
        }
    }

    fn try_recv(&mut self) -> Option<MountResult> {
        let result = self.res_rx.try_recv().ok()?;
        self.finish_slot(result.worker_id);
        Some(result)
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<MountResult> {
        let result = self.res_rx.recv_timeout(timeout).ok()?;
        self.finish_slot(result.worker_id);
        Some(result)
    }
}

type AllDrivesWorker = DriveWorker<(), AllDrivesSample>;
type SupplementalMountsWorker = DriveWorker<(), SupplementalMountsSample>;

/// Cap on simultaneous per-mount workers: steady state keeps one idle worker,
/// and extra workers allow parallel drive-menu refreshes and switching away
/// from stalled drives without unbounded threads.
const MAX_MOUNT_WORKERS: usize = 8;

enum PollWorker<U> {
    Update(U),
    Pending,
    Disconnected,
}

enum WaitWorker<U> {
    Update(U),
    Timeout,
    Disconnected,
}

/// A persistent single-slot background worker: at most one query is in flight
/// and at most one coalesced follow-up is queued, so slow drives can neither
/// block the caller nor back up the channel.
struct DriveWorker<Q, U> {
    tx: Sender<Q>,
    rx: Receiver<U>,
    in_flight: bool,
    queued: Option<Q>,
    coalesce: fn(Option<Q>, Q) -> Q,
}

impl<Q: Send + 'static, U: Send + 'static> DriveWorker<Q, U> {
    fn spawn<Init, F>(name: &str, coalesce: fn(Option<Q>, Q) -> Q, init: Init) -> Option<Self>
    where
        Init: FnOnce() -> Option<F> + Send + 'static,
        F: FnMut(Q) -> U,
    {
        let (req_tx, req_rx) = mpsc::channel::<Q>();
        let (res_tx, res_rx) = mpsc::channel::<U>();
        thread::Builder::new()
            .name(String::from(name))
            .spawn(move || {
                let Some(mut handle) = init() else {
                    return;
                };
                while let Ok(query) = req_rx.recv() {
                    let update = handle(query);
                    if res_tx.send(update).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            tx: req_tx,
            rx: res_rx,
            in_flight: false,
            queued: None,
            coalesce,
        })
    }

    fn is_busy(&self) -> bool {
        self.in_flight
    }

    /// Submit `query`, coalescing into `queued` when a query is already in
    /// flight. Returns `false` if the worker thread has disconnected.
    fn enqueue(&mut self, query: Q) -> bool {
        if !self.in_flight {
            if self.tx.send(query).is_ok() {
                self.in_flight = true;
                return true;
            }
            return false;
        }
        self.queued = Some((self.coalesce)(self.queued.take(), query));
        true
    }

    fn finish_one(&mut self, update: U) -> U {
        self.in_flight = false;
        if let Some(next) = self.queued.take() {
            let _ = self.enqueue(next);
        }
        update
    }

    fn poll(&mut self) -> PollWorker<U> {
        if !self.in_flight {
            return PollWorker::Pending;
        }
        match self.rx.try_recv() {
            Ok(update) => PollWorker::Update(self.finish_one(update)),
            Err(TryRecvError::Empty) => PollWorker::Pending,
            Err(TryRecvError::Disconnected) => {
                self.in_flight = false;
                self.queued = None;
                PollWorker::Disconnected
            }
        }
    }

    fn recv_timeout(&mut self, timeout: Duration) -> WaitWorker<U> {
        if !self.in_flight {
            return WaitWorker::Timeout;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(update) => WaitWorker::Update(self.finish_one(update)),
            Err(RecvTimeoutError::Timeout) => WaitWorker::Timeout,
            Err(RecvTimeoutError::Disconnected) => {
                self.in_flight = false;
                self.queued = None;
                WaitWorker::Disconnected
            }
        }
    }
}

fn coalesce_all(_queued: Option<()>, _next: ()) {}

fn spawn_all_drives_worker(had_disks: bool) -> Option<AllDrivesWorker> {
    DriveWorker::spawn("topos-drives", coalesce_all, move || {
        let mut list = scanner::DriveList::with_known_drives(had_disks)?;
        Some(move |()| {
            let started_at = Instant::now();
            let drives = list.refresh_all();
            let finished_at = Instant::now();
            AllDrivesSample {
                started_at,
                finished_at,
                drives,
            }
        })
    })
}

fn spawn_supplemental_mounts_worker(
    enumerate: SupplementalMounts,
) -> Option<SupplementalMountsWorker> {
    DriveWorker::spawn("topos-mounts-extra", coalesce_all, move || {
        Some(move |()| {
            let started_at = Instant::now();
            let mounts = enumerate();
            SupplementalMountsSample { started_at, mounts }
        })
    })
}

/// How a wheel-up / zoom-in gesture should act on the current view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WheelZoomTarget {
    /// An item is selected on the current view and lies deeper than the
    /// current zoom: step one level into this child folder.
    SelectedStep(Vec<usize>),
    /// An item is selected on the current view and the view is already at
    /// that item's folder (the selected folder itself, or a selected file's
    /// containing folder): stop here instead of drifting to unrelated tiles.
    SelectedReached,
    /// No item is selected on the current view: fall back to the hovered
    /// folder under the pointer.
    Unselected,
}

/// Active gesture constraint passed to [`Session::zoom_hint_with_anchor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelHintAnchor<'a> {
    /// No active gesture constraint; scroll-up follows selection or pointer.
    None,
    /// An active unselected gesture is anchored to this absolute folder path.
    Folder(&'a [usize]),
    /// An in-flight gesture was stopped by a mid-gesture rescan and will not
    /// zoom in further until a new gesture starts.
    Stopped,
}

/// What [`Session::delete_request`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteRequest {
    /// Ask first; call [`Session::delete_confirmed`] with `node_path` and
    /// `generation` on a yes.
    Confirm {
        node_path: Vec<usize>,
        fs_path: PathBuf,
        size: u64,
        /// The tree the question was about; the answer applies only to it.
        generation: u64,
    },
    /// The move to the Recycle Bin has started.
    Started,
    /// Nothing to delete now; [`Session::status`] says why.
    Refused,
}

/// Background work, as the progress bars show it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Activity {
    /// A scan; `done` is the share finished (0 to 0.99) when the last scan
    /// of the same root gives an estimate, `None` when nothing does.
    Scanning { done: Option<f32> },
    /// Moving the selection to the Recycle Bin.
    Deleting,
}

pub struct Session {
    drives: Vec<DriveInfo>,
    /// What Reload scans: a drive root or any folder.
    target: Option<PathBuf>,
    scan: Option<ScanJob>,
    trash: Option<TrashJob>,
    scanned: Option<Scanned>,
    /// Bumped whenever `scanned` changes, so cached views go stale.
    generation: u64,
    /// Index path of the folder filling the map.
    zoom: Vec<usize>,
    /// Index path (from the scan root) of the selected file or folder.
    selected: Option<Vec<usize>>,
    /// Whether the current selection was explicitly made by the user (click or
    /// arrow keys) and therefore locks wheel-up/pinch-out zoom to it, rather
    /// than being an automatic landmark left by [`Self::zoom_out`].
    selection_locks_wheel: bool,
    pub settings: Settings,
    /// Whether Windows apps are set to dark, which the System appearance
    /// follows; the shell keeps it current.
    pub system_dark: bool,
    status: String,
    /// Where each drive's last scan is kept; `None` turns the cache off.
    cache_dir: Option<PathBuf>,
    /// The cache reader for the running scan's root.
    cached: Option<Receiver<Cached>>,
    /// Set while the map on screen is an earlier scan: when it was taken.
    stale_since: Option<i64>,
    /// How long the cached map took to read, for the status line.
    cache_read_in: Option<Duration>,
    /// Files the running scan should find (from the root's last scan).
    expected_files: Option<u64>,
    /// Folders zoomed away from, most recent last (Back), and the ones Back
    /// left (Forward).
    back: Vec<Vec<usize>>,
    forward: Vec<Vec<usize>>,
    /// Persistent background worker for full drive-list refreshes (used when
    /// no fast non-blocking mount-discovery hook is installed).
    all_drives_refresh: Option<AllDrivesWorker>,
    /// Persistent background worker for supplemental mount-path enumeration
    /// (volumes without drive letters, such as NTFS folder mount points).
    supplemental_refresh: Option<SupplementalMountsWorker>,
    /// Bounded pool of per-mount storage workers, kept independent of full
    /// enumeration and of any stalled volume.
    mount_pool: Option<MountPool>,
    /// Direct, fallible single-mount storage probe used by `mount_pool`.
    mount_probe: Option<MountProbe>,
    /// Fast, non-blocking mount-root discovery hook (e.g. Win32
    /// `GetLogicalDrives` + `GetDriveType`), keeping mount discovery
    /// independent of per-volume capacity and volume-information queries.
    mount_discover: Option<MountDiscover>,
    /// Optional supplemental mount-path enumerator run asynchronously alongside
    /// `mount_discover` without running capacity queries, leaving all storage
    /// checks to the per-mount workers.
    supplemental_mounts: Option<SupplementalMounts>,
    /// Optional OS volume-identity hook (e.g. Win32 `GetVolumePathName` +
    /// `GetVolumeInformation`) run on scan and delete workers to resolve any
    /// path—including differently cased paths inside NTFS folder mounts or
    /// restricted subfolders—to its actual `(mount_root, serial)` independently
    /// of free-space permissions.
    volume_identity: Option<VolumeIdentity>,
    /// Latest mount-root membership from `mount_discover` (plus supplemental
    /// folder mounts), mapped to `(display_mount, discovered_at)` keyed by
    /// [`MountKey`]. Kept separate from probe availability so a stale
    /// `Unavailable` result never discards a newer `Available` probe after
    /// arrival.
    discovered_mounts: Option<HashMap<MountKey, (String, Instant)>>,
    /// Timestamp when a mount was last removed by rediscovery or confirmed
    /// unavailable (e.g. ejected media), preventing pre-removal probes from
    /// re-inserting stale readings after unplug or eject/re-insert.
    mount_removed_at: HashMap<MountKey, Instant>,
    /// Last confirmed OS volume identity `(serial, sampled_at)` per mount
    /// point, timestamped independently of capacity-only readings so a later
    /// capacity probe never makes an older serial look newer than a scan.
    drive_volume_id: HashMap<MountKey, (u32, Instant)>,
    /// OS volume mount and serial captured when the currently displayed scan
    /// started, checked before Recycle Bin deletion and on volume probes so a
    /// swapped volume reusing the same path cannot be modified by an old map.
    scanned_volume: Option<ScannedVolume>,
    /// When the currently displayed live scan started (used to detect post-scan
    /// serial transitions even if `scanned_volume` could not be captured).
    scanned_started_at: Option<Instant>,
    /// Sample window `(started_at, finished_at)` of the newest committed
    /// measurement for each mount, used symmetrically across workers so older
    /// samples never overwrite newer ones and overlapping samples re-probe.
    drive_sampled_at: HashMap<MountKey, (Instant, Instant)>,
}

/// How many folders Back remembers.
const HISTORY_LIMIT: usize = 100;

impl Session {
    /// A session over `drives` that starts scanning `start`, or the first
    /// drive when there is none, keeping drives' last scans in `cache_dir`.
    #[must_use]
    pub fn new(start: Option<PathBuf>, drives: Vec<DriveInfo>, cache_dir: Option<PathBuf>) -> Self {
        let mut session = Self::new_paused(start, drives, cache_dir);
        session.start_initial_scan();
        session
    }

    /// Construct a session without starting the initial scan yet, so callers
    /// can install platform hooks (such as [`Self::set_mount_probe`] and
    /// [`Self::set_volume_identity`]) before calling [`Self::start_initial_scan`].
    #[must_use]
    pub fn new_paused(
        start: Option<PathBuf>,
        drives: Vec<DriveInfo>,
        cache_dir: Option<PathBuf>,
    ) -> Self {
        let target = start.or_else(|| drives.first().map(|drive| PathBuf::from(&drive.mount)));
        let status = if target.is_some() {
            String::from("Pick a drive to scan.")
        } else {
            String::from("No drives found.")
        };
        Self {
            drives,
            target,
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status,
            cache_dir,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: None,
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        }
    }

    /// Begin scanning the initial target chosen by [`Self::new_paused`].
    pub fn start_initial_scan(&mut self) {
        if let Some(root) = self.target.clone() {
            self.start_scan(root);
        }
    }

    #[must_use]
    pub fn drives(&self) -> &[DriveInfo] {
        &self.drives
    }

    #[must_use]
    pub fn target(&self) -> Option<&Path> {
        self.target.as_deref()
    }

    #[must_use]
    pub fn scanned(&self) -> Option<&Scanned> {
        self.scanned.as_ref()
    }

    #[must_use]
    pub fn zoom(&self) -> &[usize] {
        &self.zoom
    }

    #[must_use]
    pub fn selected(&self) -> Option<&[usize]> {
        self.selected.as_deref()
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn set_status(&mut self, status: String) {
        self.status = status;
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    #[must_use]
    pub fn is_deleting(&self) -> bool {
        self.trash.is_some()
    }

    /// Whether the target is a whole drive (so it has free space to show).
    #[must_use]
    pub fn target_is_drive(&self) -> bool {
        self.target.as_deref().is_some_and(|target| {
            self.drives
                .iter()
                .any(|drive| Path::new(&drive.mount) == target)
        })
    }

    /// What background work is running, for the progress bars.
    #[must_use]
    pub fn activity(&self) -> Option<Activity> {
        if let Some(job) = &self.scan {
            let (files, ..) = job.progress.snapshot();
            return Some(Activity::Scanning {
                done: share_done(files, self.expected_files),
            });
        }
        self.trash.as_ref().map(|_| Activity::Deleting)
    }

    /// Whether background work is running, so the shell should keep
    /// calling [`Self::poll`].
    #[must_use]
    pub fn busy(&self) -> bool {
        self.has_fast_work() || self.is_refreshing_drives()
    }

    /// Whether high-frequency background work (scan, delete, or cache read)
    /// is running and should be polled at the scan animation cadence.
    #[must_use]
    pub fn has_fast_work(&self) -> bool {
        self.scan.is_some() || self.trash.is_some() || self.cached.is_some()
    }

    /// Whether a background drive-space refresh is currently in flight.
    #[must_use]
    pub fn is_refreshing_drives(&self) -> bool {
        self.all_drives_refresh
            .as_ref()
            .is_some_and(DriveWorker::is_busy)
            || self
                .supplemental_refresh
                .as_ref()
                .is_some_and(DriveWorker::is_busy)
            || self.mount_pool.as_ref().is_some_and(MountPool::is_busy)
    }

    /// Install a direct, fallible single-mount storage probe (such as Win32
    /// `GetDiskFreeSpaceEx`) used by [`Self::refresh_target_drive_space`] so
    /// periodic checks touch only the active volume and never probe unrelated
    /// drives or publish stale cached values on failure.
    pub fn set_mount_probe<F>(&mut self, probe: F)
    where
        F: Fn(&str) -> MountProbeResult + Send + Sync + 'static,
    {
        self.mount_pool = None;
        self.mount_probe = Some(Arc::new(probe));
    }

    /// Install a fast, non-blocking mount discovery hook (such as Win32
    /// `GetLogicalDrives` + `GetDriveType`). When paired with
    /// [`Self::set_mount_probe`], full drive refreshes discover mounts
    /// immediately without calling `GetVolumeInformationW` and probe each
    /// volume's capacity independently on the bounded mount pool.
    pub fn set_mount_discover<F>(&mut self, discover: F)
    where
        F: Fn(&[String]) -> Vec<String> + Send + Sync + 'static,
    {
        self.mount_discover = Some(Arc::new(discover));
    }

    /// Install an optional background mount-path enumerator run alongside
    /// [`Self::set_mount_discover`] to pick up newly mounted volumes without
    /// drive letters (such as NTFS folder mount points), leaving capacity
    /// queries strictly to the per-mount workers.
    pub fn set_supplemental_mounts<F>(&mut self, enumerate: F)
    where
        F: Fn() -> Vec<String> + Send + Sync + 'static,
    {
        self.supplemental_refresh = None;
        self.supplemental_mounts = Some(Arc::new(enumerate));
    }

    /// Install an OS volume-identity hook (such as Win32 `GetVolumePathName` +
    /// `GetVolumeInformation`) used on scan and delete workers to resolve any
    /// path to its actual `(mount_root, volume_serial)` independently of
    /// volume-root free-space permissions.
    pub fn set_volume_identity<F>(&mut self, identity: F)
    where
        F: Fn(&Path) -> Option<(String, u32)> + Send + Sync + 'static,
    {
        self.volume_identity = Some(Arc::new(identity));
    }

    /// When the map on screen is an earlier scan of the target (shown while
    /// it is rescanned): when that scan was taken.
    #[must_use]
    pub fn stale_since(&self) -> Option<i64> {
        self.stale_since
    }

    /// Whether Delete can act now: something is selected, the map is the
    /// latest scan, and no other delete is running.
    #[must_use]
    pub fn can_delete(&self) -> bool {
        self.selected.as_ref().is_some_and(|path| !path.is_empty())
            && self.stale_since.is_none()
            && self.trash.is_none()
    }

    fn cache_file(&self, root: &Path) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        let is_drive = self
            .drives
            .iter()
            .any(|drive| Path::new(&drive.mount) == root);
        is_drive.then(|| cache::file_for(dir, root))
    }

    /// The drive holding `path`: the one whose mount point is its longest
    /// prefix.
    #[must_use]
    pub fn drive_of(&self, path: &Path) -> Option<&DriveInfo> {
        self.drives
            .iter()
            .filter(|drive| path_on_mount(path, &drive.mount))
            .max_by_key(|drive| mount_depth(&drive.mount))
    }

    /// Start a worker-thread scan of `root`, cancelling any scan still
    /// running. A map of the same root stays on screen, marked as old, until
    /// the new scan replaces it; for another root the map is dropped and the
    /// root's cached scan (if any) is read to show meanwhile.
    pub fn start_scan(&mut self, root: PathBuf) {
        self.stop_scan();
        self.cached = None;
        self.expected_files = None;
        let same_root = self
            .scanned
            .as_ref()
            .is_some_and(|scanned| scanned.root == root);
        if same_root {
            if let Some(scanned) = &self.scanned {
                self.stale_since = Some(scanned.scanned_at);
                self.expected_files = Some(scanned.stats.files);
            }
        } else {
            if let Some(old) = self.scanned.take() {
                // Freeing millions of nodes takes a moment; keep it off the UI.
                thread::spawn(move || drop(old));
            }
            self.scanned_volume = None;
            self.scanned_started_at = None;
            self.stale_since = None;
            self.zoom.clear();
            self.selected = None;
            self.selection_locks_wheel = false;
            self.back.clear();
            self.forward.clear();
            self.generation += 1;
            if let Some(file) = self.cache_file(&root) {
                self.cached = Some(read_cache(file, root.to_string_lossy().into_owned()));
            }
        }
        self.cache_read_in = None;
        self.target = Some(root.clone());
        let progress = Arc::new(ScanProgress::new());
        let (tx, rx) = mpsc::channel();
        let worker_root = root.clone();
        let worker_progress = Arc::clone(&progress);
        let scan_identity = self.volume_identity.as_ref().map(Arc::clone);
        let scan_probe = self.mount_probe.as_ref().map(Arc::clone);
        let fallback_mount = self.drive_of(&root).map(|drive| drive.mount.clone());
        thread::spawn(move || {
            let scanned_vol = if let Some(identify) = scan_identity {
                let probed_at = Instant::now();
                identify(&worker_root).map(|(mount, volume_id)| ScannedVolume {
                    mount,
                    volume_id,
                    probed_at,
                })
            } else {
                scan_probe.and_then(|probe| {
                    let mount = fallback_mount?;
                    let probed_at = Instant::now();
                    match probe(&mount) {
                        MountProbeResult::Available {
                            volume_id: Some(volume_id),
                            ..
                        } => Some(ScannedVolume {
                            mount,
                            volume_id,
                            probed_at,
                        }),
                        _ => None,
                    }
                })
            };
            let outcome = scanner::scan(&worker_root, &worker_progress);
            // The session may have moved on (cancelled or closed); fine.
            let _ = tx.send((outcome, scanned_vol));
        });
        self.status = format!("Scanning {} …", root.display());
        self.scan = Some(ScanJob {
            root,
            progress,
            rx,
            started: Instant::now(),
            serial_changed_mount: None,
        });
    }

    pub fn reload(&mut self) {
        if let Some(root) = self.target.clone() {
            self.start_scan(root);
        }
    }

    /// Cancel the running scan, if any; its worker stops at the next folder.
    pub fn stop_scan(&mut self) {
        if let Some(job) = self.scan.take() {
            job.progress.cancel();
            self.status = format!("Stopped scanning {}.", job.root.display());
        }
    }

    /// Collect finished background work. Returns whether anything changed.
    pub fn poll(&mut self) -> bool {
        let cached = self.poll_cache();
        let scanned = self.poll_scan();
        let trashed = self.poll_trash();
        let drives = self.poll_drives();
        cached || scanned || trashed || drives
    }

    /// Request a full drive-list and free-space refresh on the background
    /// worker(s). When fast mount discovery and per-mount probing are both
    /// installed, mount arrival/removal is discovered immediately and each
    /// volume's capacity is probed independently so a stalled volume never
    /// blocks other drives. Returns whether mount discovery immediately pruned
    /// any removed drive from the list so the caller can repaint right away.
    pub fn refresh_drives(&mut self) -> bool {
        if self.mount_discover.is_some() && self.mount_probe.is_some() {
            self.discover_and_enqueue_mounts().0
        } else {
            self.enqueue_all_drives();
            false
        }
    }

    /// Refresh only the capacity and free space of the drive holding the
    /// current target on its dedicated worker, independent of full enumeration
    /// and without probing unrelated volumes.
    pub fn refresh_target_drive_space(&mut self) {
        if let Some(mount) = self.active_target_mount() {
            self.enqueue_mount_space(MountRequest {
                mount,
                exact: false,
                allow_insert: false,
            });
        }
    }

    /// Request a full drive refresh and wait up to `timeout` for it to land,
    /// applying any updates received in time. Always queues a fresh snapshot
    /// even if an older refresh is already running or waiting to be collected,
    /// while keeping the total wait bounded by `timeout`. Returns whether the
    /// drive list or any drive's capacity/free space changed.
    pub fn refresh_drives_and_wait(&mut self, timeout: Duration) -> bool {
        if self.mount_discover.is_some() && self.mount_probe.is_some() {
            return self.refresh_discovered_and_wait(timeout);
        }
        if !self.enqueue_all_drives() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let mut changed = false;
        while let Some(worker) = self.all_drives_refresh.as_mut() {
            if !worker.is_busy() {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match worker.recv_timeout(remaining) {
                WaitWorker::Update(sample) => {
                    if self.update_drives_sample(sample) {
                        changed = true;
                    }
                    if !self
                        .all_drives_refresh
                        .as_ref()
                        .is_some_and(DriveWorker::is_busy)
                    {
                        break;
                    }
                }
                WaitWorker::Timeout => break,
                WaitWorker::Disconnected => {
                    self.all_drives_refresh = None;
                    break;
                }
            }
        }
        changed
    }

    /// Longest-prefix mount match for `path` across both listed picker drives
    /// and previously discovered mounts (so an identity-less scan whose
    /// capacity probe failed can still be matched to its discovered mount).
    fn mount_of(&self, path: &Path) -> Option<String> {
        self.drives
            .iter()
            .map(|drive| drive.mount.as_str())
            .chain(
                self.discovered_mounts
                    .iter()
                    .flat_map(|active| active.values().map(|(mount, _)| mount.as_str())),
            )
            .filter(|mount| path_on_mount(path, mount))
            .max_by_key(|mount| mount_depth(mount))
            .map(str::to_owned)
    }

    /// The mount currently holding the active target or displayed scan, if any.
    /// Prefers the OS-resolved volume mount captured during the scan (so
    /// differently cased paths inside NTFS folder mounts match the mounted
    /// volume rather than its parent drive), falling back to lexical longest
    /// prefix matching across listed and discovered mounts when no resolved
    /// mount is available.
    fn active_target_mount(&self) -> Option<String> {
        if let Some(vol) = &self.scanned_volume {
            if let Some(drive) = self
                .drives
                .iter()
                .find(|drive| mounts_equal(&drive.mount, &vol.mount))
            {
                return Some(drive.mount.clone());
            }
            return Some(vol.mount.clone());
        }
        self.target
            .as_deref()
            .and_then(|target| self.mount_of(target))
            .or_else(|| {
                self.scanned
                    .as_ref()
                    .and_then(|scanned| self.mount_of(&scanned.root))
            })
    }

    /// Clear the displayed map, selection, and pending delete confirmations
    /// belonging to a replaced volume without cancelling an in-flight reload
    /// already scanning the replacement volume.
    fn invalidate_replaced_map(&mut self, replaced_mount: &str) {
        if let Some(old) = self.scanned.take() {
            thread::spawn(move || drop(old));
        }
        self.scanned_volume = None;
        self.scanned_started_at = None;
        self.stale_since = None;
        self.cache_read_in = None;
        self.zoom.clear();
        self.selected = None;
        self.selection_locks_wheel = false;
        self.back.clear();
        self.forward.clear();
        self.generation += 1;
        if self.scan.is_none() {
            self.cached = None;
            self.expected_files = None;
            self.target = None;
            self.status = if self.drives.is_empty() {
                String::from("No drives found.")
            } else {
                format!("{replaced_mount} was replaced.")
            };
        }
    }

    /// Clear any active scan, map, selection, and pending delete confirmation
    /// belonging to a volume that has been removed or ejected. Bumping
    /// `generation` enforces the map-bound delete invariant so a replacement
    /// volume reusing the same drive letter cannot be modified by an earlier
    /// confirmation and selecting it triggers a fresh scan.
    fn invalidate_removed_target(&mut self, removed_mount: &str) {
        if let Some(job) = self.scan.take() {
            job.progress.cancel();
        }
        self.cached = None;
        self.expected_files = None;
        if let Some(old) = self.scanned.take() {
            thread::spawn(move || drop(old));
        }
        self.scanned_volume = None;
        self.scanned_started_at = None;
        self.drive_volume_id.remove(&MountKey::new(removed_mount));
        self.target = None;
        self.stale_since = None;
        self.cache_read_in = None;
        self.zoom.clear();
        self.selected = None;
        self.selection_locks_wheel = false;
        self.back.clear();
        self.forward.clear();
        self.generation += 1;
        self.status = if self.drives.is_empty() {
            String::from("No drives found.")
        } else {
            format!("{removed_mount} was removed.")
        };
    }

    /// Run non-blocking mount discovery, prune genuinely unmounted drives,
    /// and enqueue exact per-mount storage probes for every discovered root.
    /// When a supplemental mount-path enumerator is installed, also queue it
    /// in the background to pick up newly mounted volumes without drive letters.
    /// Returns `(mounts_pruned, discovered_mounts)`.
    fn discover_and_enqueue_mounts(&mut self) -> (bool, Vec<String>) {
        let Some(discover) = self.mount_discover.as_ref().map(Arc::clone) else {
            return (false, Vec::new());
        };
        let mut known: Vec<String> = self
            .drives
            .iter()
            .map(|drive| drive.mount.clone())
            .collect();
        if let Some(prev) = &self.discovered_mounts {
            for (key, (mount, discovered_at)) in prev {
                let confirmed_removed = self
                    .mount_removed_at
                    .get(key)
                    .is_some_and(|&removed_at| removed_at >= *discovered_at);
                if !confirmed_removed && !known.iter().any(|existing| mounts_equal(existing, mount))
                {
                    known.push(mount.clone());
                }
            }
        }
        let discovered_at = Instant::now();
        let mut active: HashMap<MountKey, (String, Instant)> = HashMap::new();
        let mut mounts = Vec::new();
        for mount in discover(&known) {
            let key = MountKey::new(&mount);
            if let std::collections::hash_map::Entry::Vacant(slot) = active.entry(key) {
                slot.insert((mount.clone(), discovered_at));
                mounts.push(mount);
            }
        }
        let active_mount = self.active_target_mount().filter(|mount| {
            let key = MountKey::new(mount);
            self.drives
                .iter()
                .any(|drive| mounts_equal(&drive.mount, mount))
                || self
                    .discovered_mounts
                    .as_ref()
                    .is_some_and(|prev| prev.contains_key(&key))
        });
        for drive in &self.drives {
            let key = MountKey::new(&drive.mount);
            if !active.contains_key(&key) {
                self.mount_removed_at.insert(key.clone(), discovered_at);
                self.drive_volume_id.remove(&key);
            }
        }
        if let Some(prev) = &self.discovered_mounts {
            for key in prev.keys() {
                if !active.contains_key(key) {
                    self.mount_removed_at.insert(key.clone(), discovered_at);
                    self.drive_volume_id.remove(key);
                }
            }
        }
        let before = self.drives.len();
        self.drives
            .retain(|drive| active.contains_key(&MountKey::new(&drive.mount)));
        self.drive_sampled_at
            .retain(|key, _| active.contains_key(key));
        self.discovered_mounts = Some(active);
        let pruned = self.drives.len() != before;
        let mut active_removed = false;
        if let Some(mount) = active_mount
            && !self
                .drives
                .iter()
                .any(|drive| mounts_equal(&drive.mount, &mount))
            && !self
                .discovered_mounts
                .as_ref()
                .is_some_and(|cur| cur.contains_key(&MountKey::new(&mount)))
        {
            self.invalidate_removed_target(&mount);
            active_removed = true;
        } else if pruned
            && self.drives.is_empty()
            && self.target.is_none()
            && self.status == "Pick a drive to scan."
        {
            self.status = String::from("No drives found.");
        }
        for mount in &mounts {
            self.enqueue_mount_space(MountRequest {
                mount: mount.clone(),
                exact: true,
                allow_insert: true,
            });
        }
        if self.supplemental_mounts.is_some() {
            self.enqueue_supplemental_refresh();
        }
        (pruned || active_removed, mounts)
    }

    fn refresh_discovered_and_wait(&mut self, timeout: Duration) -> bool {
        let started_at = Instant::now();
        let (mut changed, mounts) = self.discover_and_enqueue_mounts();
        let mut waiting: HashSet<MountKey> = mounts.iter().map(|m| MountKey::new(m)).collect();
        let mut supplemental_fresh = self.supplemental_mounts.is_none();
        let deadline = started_at + timeout;
        loop {
            while !waiting.is_empty() {
                for mount in self.poll_supplemental_until(started_at, &mut supplemental_fresh) {
                    waiting.insert(MountKey::new(&mount));
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                // While supplemental folder discovery is still in flight, cap
                // each mount-pool wait slice so newly discovered folder mounts
                // are queued promptly even if a lettered drive stalls.
                let wait_slice = if !supplemental_fresh
                    && self
                        .supplemental_refresh
                        .as_ref()
                        .is_some_and(DriveWorker::is_busy)
                {
                    remaining.min(Duration::from_millis(10))
                } else {
                    remaining
                };
                let Some(pool) = self.mount_pool.as_mut() else {
                    break;
                };
                if !pool.is_busy() {
                    break;
                }
                let Some(result) = pool.recv_timeout(wait_slice) else {
                    if wait_slice < remaining {
                        continue;
                    }
                    break;
                };
                let mount_key = MountKey::new(&result.mount);
                let fulfills_discovery =
                    result.started_at >= started_at && result.exact && result.allow_insert;
                if self.apply_mount_result(result) {
                    changed = true;
                }
                if fulfills_discovery {
                    waiting.remove(&mount_key);
                }
            }
            for mount in self.poll_supplemental_until(started_at, &mut supplemental_fresh) {
                waiting.insert(MountKey::new(&mount));
            }
            if Instant::now() >= deadline {
                break;
            }
            if !waiting.is_empty() {
                continue;
            }
            if supplemental_fresh {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Some(worker) = self.supplemental_refresh.as_mut() else {
                break;
            };
            if !worker.is_busy() {
                break;
            }
            match worker.recv_timeout(remaining) {
                WaitWorker::Update(sample) => {
                    let fresh_enough = sample.started_at >= started_at;
                    for mount in self.enqueue_supplemental_mounts(sample) {
                        waiting.insert(MountKey::new(&mount));
                    }
                    if fresh_enough {
                        supplemental_fresh = true;
                    }
                }
                WaitWorker::Timeout => break,
                WaitWorker::Disconnected => {
                    self.supplemental_refresh = None;
                    break;
                }
            }
        }
        changed
    }

    fn poll_supplemental_until(&mut self, started_at: Instant, fresh: &mut bool) -> Vec<String> {
        let mut enqueued = Vec::new();
        while let Some(worker) = self.supplemental_refresh.as_mut() {
            match worker.poll() {
                PollWorker::Update(sample) => {
                    if sample.started_at >= started_at {
                        *fresh = true;
                    }
                    enqueued.extend(self.enqueue_supplemental_mounts(sample));
                }
                PollWorker::Pending => break,
                PollWorker::Disconnected => {
                    self.supplemental_refresh = None;
                    *fresh = true;
                    break;
                }
            }
        }
        enqueued
    }

    /// Enqueue off-thread validation and capacity probes for any mount returned
    /// by supplemental mount-path enumeration (such as a newly mounted NTFS
    /// folder volume) that is not already tracked by `discovered_mounts`.
    fn enqueue_supplemental_mounts(&mut self, sample: SupplementalMountsSample) -> Vec<String> {
        let Some(discover) = self.mount_discover.as_ref().map(Arc::clone) else {
            return Vec::new();
        };
        let mut seen_extra = HashSet::new();
        let extra: Vec<String> = sample
            .mounts
            .into_iter()
            .filter(|mount| {
                let key = MountKey::new(mount);
                seen_extra.insert(key.clone())
                    && self
                        .discovered_mounts
                        .as_ref()
                        .is_none_or(|active| !active.contains_key(&key))
            })
            .collect();
        if extra.is_empty() {
            return Vec::new();
        }
        let discovered_at = Instant::now();
        let confirmed: HashSet<MountKey> =
            discover(&extra).iter().map(|m| MountKey::new(m)).collect();
        let mut enqueued = Vec::new();
        for mount in extra {
            let key = MountKey::new(&mount);
            if !confirmed.contains(&key) {
                continue;
            }
            if self
                .discovered_mounts
                .as_ref()
                .is_some_and(|active| active.contains_key(&key))
            {
                continue;
            }
            if let Some(active) = self.discovered_mounts.as_mut() {
                active.insert(key, (mount.clone(), discovered_at));
            }
            if self.enqueue_mount_space(MountRequest {
                mount: mount.clone(),
                exact: true,
                allow_insert: true,
            }) {
                enqueued.push(mount);
            }
        }
        enqueued
    }

    /// Replace the drive list with a fresh OS snapshot. Returns whether
    /// the drive list, any drive's capacity/free space, or the empty-drives
    /// status message changed.
    pub fn update_drives(&mut self, fresh: Vec<DriveInfo>) -> bool {
        let now = Instant::now();
        self.update_drives_sample(AllDrivesSample {
            started_at: now,
            finished_at: now,
            drives: fresh,
        })
    }

    /// Merge a full-enumeration snapshot captured over `[started_at, finished_at]`,
    /// preserving any per-mount reading that was sampled more recently or whose
    /// storage query failed (`total_bytes == 0`) while we already hold a valid
    /// reading. Any mount whose reading overlapped the enumeration window and
    /// disagrees with the full snapshot is re-probed directly to establish the
    /// exact post-overlap value.
    fn update_drives_sample(&mut self, sample: AllDrivesSample) -> bool {
        let AllDrivesSample {
            started_at,
            finished_at,
            drives: fresh,
        } = sample;
        let active_mount = self.active_target_mount().filter(|mount| {
            self.drives
                .iter()
                .any(|drive| mounts_equal(&drive.mount, mount))
        });
        let mut merged: Vec<DriveInfo> = Vec::with_capacity(fresh.len());
        let mut overlapping: Vec<(String, bool)> = Vec::new();
        for drive in fresh {
            let key = MountKey::new(&drive.mount);
            if let Some(removed_at) = self.mount_removed_at.get(&key).copied() {
                if finished_at < removed_at {
                    continue;
                }
                if started_at <= removed_at {
                    overlapping.push((drive.mount, true));
                    continue;
                }
            }
            if merged.iter().any(|d| mounts_equal(&d.mount, &drive.mount)) {
                continue;
            }
            let existing = self
                .drives
                .iter()
                .find(|d| mounts_equal(&d.mount, &drive.mount));
            let prev_window = self.drive_sampled_at.get(&key).copied();
            let failed_storage = drive.total_bytes == 0;
            if let Some(existing) = existing {
                if failed_storage && existing.total_bytes > 0 {
                    merged.push(existing.clone());
                    continue;
                }
                if let Some((prev_start, prev_end)) = prev_window {
                    if finished_at < prev_start {
                        // Incoming full sample finished strictly before existing.
                        merged.push(existing.clone());
                        continue;
                    }
                    if prev_end >= started_at {
                        // Overlapping windows: preserve existing and re-probe if they disagree.
                        if !failed_storage && *existing != drive {
                            overlapping.push((drive.mount, false));
                        }
                        merged.push(existing.clone());
                        continue;
                    }
                }
            }
            if !failed_storage {
                self.drive_sampled_at.insert(key, (started_at, finished_at));
            }
            merged.push(drive);
        }
        // Reconcile drives missing from this snapshot against newer or
        // overlapping per-mount readings so a delayed full enumeration never
        // drops a drive or invalidates a scan confirmed more recently.
        for existing in &self.drives {
            if merged
                .iter()
                .any(|drive| mounts_equal(&drive.mount, &existing.mount))
            {
                continue;
            }
            if let Some((prev_start, prev_end)) = self
                .drive_sampled_at
                .get(&MountKey::new(&existing.mount))
                .copied()
            {
                if finished_at < prev_start {
                    merged.push(existing.clone());
                    continue;
                }
                if prev_end >= started_at {
                    merged.push(existing.clone());
                    overlapping.push((existing.mount.clone(), true));
                    continue;
                }
            }
        }
        merged.sort_by(|a, b| a.mount.cmp(&b.mount));
        let merged_keys: HashSet<MountKey> =
            merged.iter().map(|d| MountKey::new(&d.mount)).collect();
        self.drive_sampled_at
            .retain(|key, _| merged_keys.contains(key));
        self.drive_volume_id
            .retain(|key, _| merged_keys.contains(key));
        let gained_drives = self.drives.is_empty() && !merged.is_empty();
        let changed = self.drives != merged;
        if changed {
            self.drives = merged;
            if let Some(mount) = active_mount
                && !self
                    .drives
                    .iter()
                    .any(|drive| mounts_equal(&drive.mount, &mount))
            {
                self.invalidate_removed_target(&mount);
            } else if gained_drives && self.target.is_none() && self.status == "No drives found." {
                self.status = String::from("Pick a drive to scan.");
            }
        }
        for (mount, allow_insert) in overlapping {
            self.enqueue_mount_space(MountRequest {
                mount,
                exact: true,
                allow_insert,
            });
        }
        changed
    }

    /// Update a single mounted drive's capacity and free space in place.
    /// Returns whether the stored drive entry changed.
    pub fn update_drive_space(&mut self, updated: DriveInfo) -> bool {
        let now = Instant::now();
        self.update_drive_space_window(updated, None, now, now, false, false, false)
    }

    fn apply_mount_result(&mut self, result: MountResult) -> bool {
        let key = MountKey::new(&result.mount);
        if self
            .discovered_mounts
            .as_ref()
            .is_some_and(|active| !active.contains_key(&key))
        {
            return false;
        }
        match result.outcome {
            MountProbeResult::Failed => false,
            MountProbeResult::Unavailable => {
                if let Some((prev_start, prev_end)) = self.drive_sampled_at.get(&key).copied() {
                    if result.finished_at < prev_start {
                        if result.allow_insert
                            && !self
                                .drives
                                .iter()
                                .any(|drive| mounts_equal(&drive.mount, &result.mount))
                        {
                            self.enqueue_mount_space(MountRequest {
                                mount: result.mount,
                                exact: true,
                                allow_insert: true,
                            });
                        }
                        return false;
                    }
                    if result.started_at <= prev_end {
                        self.enqueue_mount_space(MountRequest {
                            mount: result.mount,
                            exact: true,
                            allow_insert: true,
                        });
                        return false;
                    }
                }
                let active_removed = self
                    .active_target_mount()
                    .is_some_and(|mount| mounts_equal(&mount, &result.mount));
                self.mount_removed_at
                    .entry(key.clone())
                    .and_modify(|ts| *ts = (*ts).max(result.finished_at))
                    .or_insert(result.finished_at);
                self.drive_sampled_at.remove(&key);
                self.drive_volume_id.remove(&key);
                let before = self.drives.len();
                self.drives
                    .retain(|drive| !mounts_equal(&drive.mount, &result.mount));
                let removed = self.drives.len() != before;
                if active_removed {
                    let newer_scan = self
                        .scan
                        .as_ref()
                        .is_some_and(|job| result.finished_at < job.started);
                    if newer_scan {
                        self.invalidate_replaced_map(&result.mount);
                    } else {
                        self.invalidate_removed_target(&result.mount);
                    }
                } else if removed
                    && self.drives.is_empty()
                    && self.target.is_none()
                    && self.status == "Pick a drive to scan."
                {
                    self.status = String::from("No drives found.");
                }
                removed || active_removed
            }
            MountProbeResult::Available { drive, volume_id } => {
                if drive.total_bytes == 0 {
                    return false;
                }
                let drive_key = MountKey::new(&drive.mount);
                if let Some(removed_at) = self.mount_removed_at.get(&drive_key).copied() {
                    if result.finished_at < removed_at {
                        return false;
                    }
                    if result.started_at <= removed_at {
                        self.enqueue_mount_space(MountRequest {
                            mount: drive.mount,
                            exact: true,
                            allow_insert: result.allow_insert,
                        });
                        return false;
                    }
                }
                self.update_drive_space_window(
                    drive,
                    volume_id,
                    result.started_at,
                    result.finished_at,
                    !result.exact,
                    result.allow_insert,
                    true,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_drive_space_window(
        &mut self,
        updated: DriveInfo,
        volume_id: Option<u32>,
        started_at: Instant,
        finished_at: Instant,
        visible_only: bool,
        allow_insert: bool,
        check_overlap: bool,
    ) -> bool {
        let key = MountKey::new(&updated.mount);
        let existing_pos = self
            .drives
            .iter()
            .position(|drive| mounts_equal(&drive.mount, &updated.mount));
        if check_overlap
            && let Some((prev_start, prev_end)) = self.drive_sampled_at.get(&key).copied()
        {
            if finished_at < prev_start {
                if existing_pos.is_none() && allow_insert {
                    self.enqueue_mount_space(MountRequest {
                        mount: updated.mount,
                        exact: true,
                        allow_insert: true,
                    });
                }
                return false;
            }
            if started_at <= prev_end {
                // Symmetric overlap resolution: another worker's sample
                // overlapped `[started_at, finished_at]`; if values disagree
                // or the mount is not yet in the picker, re-probe strictly
                // after both so the final reading does not depend on delivery
                // order and discovery insertion is not lost.
                let missing_entry = existing_pos.is_none() && allow_insert;
                let space_disagrees = existing_pos.is_some_and(|pos| {
                    self.drives[pos].total_bytes != updated.total_bytes
                        || self.drives[pos].free_bytes != updated.free_bytes
                });
                let serial_disagrees = volume_id.is_some_and(|new_id| {
                    self.drive_volume_id
                        .get(&key)
                        .is_some_and(|&(old_id, _)| old_id != new_id)
                        || self.scanned_volume.as_ref().is_some_and(|sv| {
                            mounts_equal(&sv.mount, &updated.mount) && sv.volume_id != new_id
                        })
                });
                if missing_entry || space_disagrees || serial_disagrees {
                    self.enqueue_mount_space(MountRequest {
                        mount: updated.mount,
                        exact: true,
                        allow_insert,
                    });
                }
                return false;
            }
        }
        let Some(pos) = existing_pos else {
            if !allow_insert {
                return volume_id.is_some_and(|new_id| {
                    self.record_drive_volume_id(&updated.mount, new_id, started_at, finished_at)
                });
            }
            let gained_drives = self.drives.is_empty();
            let insert_at = self
                .drives
                .partition_point(|drive| drive.mount < updated.mount);
            let mount = updated.mount.clone();
            self.drive_sampled_at.insert(key, (started_at, finished_at));
            self.drives.insert(insert_at, updated);
            let invalidated = volume_id.is_some_and(|new_id| {
                self.record_drive_volume_id(&mount, new_id, started_at, finished_at)
            });
            if !invalidated
                && gained_drives
                && self.target.is_none()
                && self.status == "No drives found."
            {
                self.status = String::from("Pick a drive to scan.");
            }
            return true;
        };
        // Advance the freshness timestamp on every successful newer probe,
        // even when the display does not need a repaint, so an older in-flight
        // full refresh cannot later overwrite this mount with a stale value.
        let mount = self.drives[pos].mount.clone();
        self.drive_sampled_at.insert(key, (started_at, finished_at));
        let invalidated = volume_id.is_some_and(|new_id| {
            self.record_drive_volume_id(&mount, new_id, started_at, finished_at)
        });
        let updated = DriveInfo {
            mount,
            total_bytes: updated.total_bytes,
            free_bytes: updated.free_bytes,
        };
        if self.drives[pos] == updated {
            return invalidated;
        }
        if !invalidated && visible_only && !drive_space_visibly_changed(&self.drives[pos], &updated)
        {
            return false;
        }
        self.drives[pos] = updated;
        true
    }

    /// Record a freshly observed volume serial for `mount` and invalidate the
    /// displayed scan if a newer serial proves the scanned volume was replaced.
    fn record_drive_volume_id(
        &mut self,
        mount: &str,
        new_id: u32,
        started_at: Instant,
        finished_at: Instant,
    ) -> bool {
        let key = MountKey::new(mount);
        let prev_drive = self.drive_volume_id.insert(key, (new_id, started_at));
        if let Some((old_id, prev_observed_at)) = prev_drive
            && old_id != new_id
            && let Some(job_root) = self
                .scan
                .as_ref()
                .filter(|job| prev_observed_at >= job.started)
                .map(|job| job.root.clone())
            && self
                .mount_of(&job_root)
                .is_some_and(|job_mount| mounts_equal(&job_mount, mount))
            && let Some(job) = self.scan.as_mut()
        {
            job.serial_changed_mount = Some(mount.to_owned());
        }
        if let Some(scanned_vol) = self.scanned_volume.as_ref()
            && mounts_equal(&scanned_vol.mount, mount)
        {
            if scanned_vol.volume_id != new_id {
                if started_at >= scanned_vol.probed_at {
                    self.invalidate_replaced_map(mount);
                    return true;
                } else if finished_at >= scanned_vol.probed_at {
                    // Probe overlapped the scan's own volume check; re-probe
                    // strictly after both instead of invalidating on stale data.
                    self.enqueue_mount_space(MountRequest {
                        mount: mount.to_owned(),
                        exact: true,
                        allow_insert: false,
                    });
                }
            }
        } else if self.scanned_volume.is_none()
            && (self.scanned.is_some() || self.scan.is_none())
            && self
                .active_target_mount()
                .is_some_and(|active| mounts_equal(&active, mount))
            && let Some((old_id, prev_observed_at)) = prev_drive
            && old_id != new_id
            && self
                .scanned_started_at
                .is_none_or(|scan_start| prev_observed_at >= scan_start)
        {
            self.invalidate_replaced_map(mount);
            return true;
        }
        false
    }

    fn enqueue_all_drives(&mut self) -> bool {
        if let Some(worker) = self.all_drives_refresh.as_mut() {
            if worker.enqueue(()) {
                return true;
            }
            self.all_drives_refresh = None;
        }
        let Some(mut worker) = spawn_all_drives_worker(!self.drives.is_empty()) else {
            return false;
        };
        if !worker.enqueue(()) {
            return false;
        }
        self.all_drives_refresh = Some(worker);
        true
    }

    fn enqueue_supplemental_refresh(&mut self) -> bool {
        if let Some(worker) = self.supplemental_refresh.as_mut() {
            if worker.enqueue(()) {
                return true;
            }
            self.supplemental_refresh = None;
        }
        let Some(enumerate) = self.supplemental_mounts.as_ref().map(Arc::clone) else {
            return false;
        };
        let Some(mut worker) = spawn_supplemental_mounts_worker(enumerate) else {
            return false;
        };
        if !worker.enqueue(()) {
            return false;
        }
        self.supplemental_refresh = Some(worker);
        true
    }

    fn enqueue_mount_space(&mut self, req: MountRequest) -> bool {
        if self.mount_pool.is_none() {
            let Some(probe) = self.mount_probe.as_ref().map(Arc::clone) else {
                return false;
            };
            self.mount_pool = Some(MountPool::new(probe));
        }
        self.mount_pool
            .as_mut()
            .is_some_and(|pool| pool.enqueue(req))
    }

    fn poll_drives(&mut self) -> bool {
        let mut changed = false;
        while let Some(worker) = self.all_drives_refresh.as_mut() {
            match worker.poll() {
                PollWorker::Update(sample) => {
                    if self.update_drives_sample(sample) {
                        changed = true;
                    }
                }
                PollWorker::Pending => break,
                PollWorker::Disconnected => {
                    self.all_drives_refresh = None;
                    break;
                }
            }
        }
        while let Some(worker) = self.supplemental_refresh.as_mut() {
            match worker.poll() {
                PollWorker::Update(sample) => {
                    let _ = self.enqueue_supplemental_mounts(sample);
                }
                PollWorker::Pending => break,
                PollWorker::Disconnected => {
                    self.supplemental_refresh = None;
                    break;
                }
            }
        }
        while let Some(result) = self.mount_pool.as_mut().and_then(MountPool::try_recv) {
            if self.apply_mount_result(result) {
                changed = true;
            }
        }
        changed
    }

    /// Take what the cache reader has sent: an estimate for progress, then
    /// the old map to show until the scan finishes.
    fn poll_cache(&mut self) -> bool {
        let Some(rx) = &self.cached else {
            return false;
        };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok(Cached::Header(header)) => {
                    self.expected_files = Some(header.stats.files);
                }
                Ok(Cached::Tree(header, tree, took)) => {
                    self.cached = None;
                    let root = PathBuf::from(&header.root);
                    let showable = self.scanned.is_none()
                        && self.scan.as_ref().is_some_and(|job| job.root == root);
                    if showable {
                        self.scanned = Some(Scanned {
                            root,
                            tree: Arc::new(tree),
                            stats: header.stats,
                            scanned_at: header.scanned_at,
                        });
                        self.stale_since = Some(header.scanned_at);
                        self.cache_read_in = Some(took);
                        self.generation += 1;
                        changed = true;
                    } else {
                        thread::spawn(move || drop(tree));
                    }
                    return changed;
                }
                Err(TryRecvError::Empty) => return changed,
                Err(TryRecvError::Disconnected) => {
                    self.cached = None;
                    return changed;
                }
            }
        }
    }

    fn poll_scan(&mut self) -> bool {
        let Some(job) = &self.scan else {
            return false;
        };
        let (outcome, scanned_vol) = match job.rx.try_recv() {
            Ok(pair) => pair,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => (
                Err(ScanError::Root(std::io::Error::other(
                    "the scan worker stopped unexpectedly",
                ))),
                None,
            ),
        };
        let scan_started = job.started;
        let serial_changed_mount = job.serial_changed_mount.clone();
        let elapsed = scan_started.elapsed();
        let root = job.root.clone();
        self.scan = None;
        match outcome {
            Ok(result) => {
                if let Some(vol) = &scanned_vol {
                    let key = MountKey::new(&vol.mount);
                    let contradicted_by_serial =
                        self.drive_volume_id
                            .get(&key)
                            .is_some_and(|&(newer_id, observed_at)| {
                                observed_at > vol.probed_at && newer_id != vol.volume_id
                            });
                    let removed_after_scan = self
                        .mount_removed_at
                        .get(&key)
                        .is_some_and(|&removed_at| removed_at > vol.probed_at);
                    if contradicted_by_serial || removed_after_scan {
                        thread::spawn(move || drop(result.root));
                        self.invalidate_replaced_map(&vol.mount);
                        return true;
                    }
                } else {
                    let replaced_mount = serial_changed_mount.or_else(|| {
                        let mount = self.mount_of(&root)?;
                        self.mount_removed_at
                            .get(&MountKey::new(&mount))
                            .is_some_and(|&removed_at| removed_at > scan_started)
                            .then_some(mount)
                    });
                    if let Some(replaced_mount) = replaced_mount {
                        thread::spawn(move || drop(result.root));
                        self.invalidate_replaced_map(&replaced_mount);
                        return true;
                    }
                }
                self.status = format!(
                    "Scanned {} in {:.1} s: {} in {} files.",
                    root.display(),
                    elapsed.as_secs_f64(),
                    pretty_bytes(result.stats.bytes),
                    group_digits(result.stats.files)
                );
                let fresh = Scanned {
                    root,
                    tree: Arc::new(result.root),
                    stats: result.stats,
                    scanned_at: now_seconds(),
                };
                if let Some(old) = self.scanned.take() {
                    // Keep the view where it was on the old map, by name.
                    self.zoom = carry_path(&old.tree, &fresh.tree, &self.zoom, true);
                    for path in self.back.iter_mut().chain(self.forward.iter_mut()) {
                        *path = carry_path(&old.tree, &fresh.tree, path, true);
                    }
                    self.selected = self.selected.as_ref().and_then(|selected| {
                        let carried = carry_path(&old.tree, &fresh.tree, selected, false);
                        (carried.len() == selected.len()).then_some(carried)
                    });
                    if self.selected.is_none() {
                        self.selection_locks_wheel = false;
                    }
                    thread::spawn(move || drop(old));
                }
                self.scanned = Some(fresh);
                if let Some(vol) = &scanned_vol {
                    let key = MountKey::new(&vol.mount);
                    if self
                        .drive_volume_id
                        .get(&key)
                        .is_none_or(|&(_, prev_t)| vol.probed_at >= prev_t)
                    {
                        self.drive_volume_id
                            .insert(key.clone(), (vol.volume_id, vol.probed_at));
                    }
                    let advance = self
                        .drive_sampled_at
                        .get(&key)
                        .is_none_or(|&(_, prev_end)| vol.probed_at > prev_end);
                    if advance {
                        self.drive_sampled_at
                            .insert(key, (vol.probed_at, vol.probed_at));
                    }
                }
                self.scanned_volume = scanned_vol;
                self.scanned_started_at = Some(scan_started);
                self.stale_since = None;
                self.cache_read_in = None;
                self.cached = None;
                self.expected_files = None;
                self.generation += 1;
                self.save_cache();
            }
            Err(ScanError::Cancelled) => {}
            Err(err) => self.status = format!("Scan of {} failed: {err}", root.display()),
        }
        true
    }

    /// Write the scan on screen to the cache, on its own thread.
    fn save_cache(&self) {
        let Some(scanned) = &self.scanned else {
            return;
        };
        let Some(file) = self.cache_file(&scanned.root) else {
            return;
        };
        let header = Header {
            root: scanned.root.to_string_lossy().into_owned(),
            scanned_at: scanned.scanned_at,
            stats: scanned.stats,
        };
        let tree = Arc::clone(&scanned.tree);
        // A failed save only means no instant map next time.
        let _ = thread::Builder::new()
            .name(String::from("topos-cache-save"))
            .stack_size(TREE_STACK_BYTES)
            .spawn(move || {
                let _ = cache::save(&file, &header, &tree);
            });
    }

    /// Status text while a scan runs: counts, the share done and time left
    /// when the root's last scan says how many files to expect, and a note
    /// when the map on screen is that last scan.
    #[must_use]
    pub fn progress_line(&self) -> Option<String> {
        let job = self.scan.as_ref()?;
        let (files, folders, bytes) = job.progress.snapshot();
        let elapsed = job.started.elapsed().as_secs_f64();
        let mut line = format!(
            "Scanning {} … {} files, {} folders, {}",
            job.root.display(),
            group_digits(files),
            group_digits(folders),
            pretty_bytes(bytes),
        );
        match progress(files, self.expected_files, elapsed) {
            Some((percent, Some(left))) => {
                line.push_str(&format!(" · {percent}% · about {left} s left"));
            }
            Some((percent, None)) => line.push_str(&format!(" · {percent}%")),
            None => line.push_str(&format!(" ({elapsed:.0} s)")),
        }
        if let Some(when) = self.stale_since.and_then(format::local_time) {
            line.push_str(&format!(" · showing the scan from {when}"));
            if let Some(took) = self.cache_read_in {
                line.push_str(&format!(" (read in {:.2} s)", took.as_secs_f64()));
            }
        }
        Some(line)
    }

    /// Filesystem path of the node at an index path.
    #[must_use]
    pub fn fs_path(&self, path: &[usize]) -> Option<PathBuf> {
        let scanned = self.scanned.as_ref()?;
        let names = scanned.tree.names_along(path)?;
        let mut out = scanned.root.clone();
        out.extend(names);
        Some(out)
    }

    /// The drive backing the free-space tile: only for a whole drive, at the
    /// top.
    #[must_use]
    pub fn free_space_drive(&self) -> Option<&DriveInfo> {
        if !self.settings.show_free_space || !self.zoom.is_empty() {
            return None;
        }
        let root = &self.scanned.as_ref()?.root;
        self.drives
            .iter()
            .find(|drive| Path::new(&drive.mount) == root)
    }

    /// Free bytes to show as a tile: only for a whole drive, at the top.
    #[must_use]
    pub fn free_space_tile(&self) -> Option<u64> {
        self.free_space_drive().map(|drive| drive.free_bytes)
    }

    pub fn select(&mut self, path: Option<Vec<usize>>) {
        self.selected = path.filter(|path| {
            self.scanned
                .as_ref()
                .is_some_and(|scanned| scanned.tree.node_at(path).is_some())
        });
        self.selection_locks_wheel = self.selected.is_some();
    }

    fn is_folder(&self, path: &[usize]) -> bool {
        self.scanned
            .as_ref()
            .and_then(|scanned| scanned.tree.node_at(path))
            .is_some_and(|node| node.is_dir())
    }

    /// Show the folder at `path`, remembering the one left for Back; a path
    /// that is not a folder, or the folder already shown, changes nothing.
    /// Returns whether the zoomed folder changed.
    fn navigate(&mut self, path: Vec<usize>) -> bool {
        if path == self.zoom || !self.is_folder(&path) {
            return false;
        }
        let left = std::mem::replace(&mut self.zoom, path);
        self.back.push(left);
        if self.back.len() > HISTORY_LIMIT {
            self.back.remove(0);
        }
        self.forward.clear();
        true
    }

    fn unlock_wheel_if_reached(&mut self) {
        if self.wheel_zoom_target() == WheelZoomTarget::SelectedReached {
            self.selection_locks_wheel = false;
        }
    }

    /// Zoom to the folder at `path`; anything else is ignored.
    pub fn zoom_to(&mut self, path: Vec<usize>) {
        // Opening a folder directly (e.g. double-clicking a folder or a file
        // inside it, where the first click selected that tile) should not
        // leave wheel-up locked once the target folder is already open. Guard
        // on `navigate` actually moving so Home/ZoomFull at the root keeps an
        // explicit selection locked.
        if self.navigate(path) {
            self.unlock_wheel_if_reached();
        }
    }

    /// One level down toward the tile at `relative` (an index path below
    /// the zoomed folder): into the zoomed folder's child that holds it, if
    /// that is a folder.
    pub fn zoom_toward(&mut self, relative: &[usize]) {
        if let Some(&first) = relative.first() {
            let mut path = self.zoom.clone();
            path.push(first);
            self.navigate(path);
        }
    }

    /// Decide how a wheel-up / zoom-in gesture acts given the current zoom and
    /// selection. Any explicit user selection inside (or equal to) the current
    /// view locks zooming strictly to that selected item's folder so scrolling
    /// or touchpad pinch inertia never drifts into unrelated areas.
    #[must_use]
    pub fn wheel_zoom_target(&self) -> WheelZoomTarget {
        if !self.selection_locks_wheel {
            return WheelZoomTarget::Unselected;
        }
        let Some(scanned) = &self.scanned else {
            return WheelZoomTarget::Unselected;
        };
        let Some(selected) = self.selected.as_deref() else {
            return WheelZoomTarget::Unselected;
        };
        if !selected.starts_with(&self.zoom) {
            return WheelZoomTarget::Unselected;
        }
        let Some(node) = scanned.tree.node_at(selected) else {
            return WheelZoomTarget::Unselected;
        };
        let target_folder = if node.is_dir() {
            selected
        } else {
            &selected[..selected.len().saturating_sub(1)]
        };
        if target_folder.len() > self.zoom.len() {
            let mut next = self.zoom.clone();
            next.push(target_folder[self.zoom.len()]);
            WheelZoomTarget::SelectedStep(next)
        } else {
            WheelZoomTarget::SelectedReached
        }
    }

    /// Zoom one level in for a mouse-wheel or touchpad gesture.
    ///
    /// When an item is selected on the current view, zooms strictly one level
    /// toward that selected item's folder and stops once reached (ignoring
    /// `pointer_folder`). When nothing is selected on the current view, steps
    /// one level toward `pointer_folder` (an absolute path from the scan root)
    /// and stops once reached. Returns whether the zoom level changed.
    pub fn zoom_wheel_in(&mut self, pointer_folder: Option<&[usize]>) -> bool {
        let before = self.zoom.len();
        match self.wheel_zoom_target() {
            WheelZoomTarget::SelectedStep(next) => {
                self.navigate(next);
            }
            WheelZoomTarget::SelectedReached => return false,
            WheelZoomTarget::Unselected => {
                if let Some(folder) = pointer_folder
                    && folder.len() > self.zoom.len()
                    && folder.starts_with(&self.zoom)
                {
                    let mut next = self.zoom.clone();
                    next.push(folder[self.zoom.len()]);
                    self.navigate(next);
                }
            }
        }
        self.zoom.len() != before
    }

    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.back_target().is_some()
    }

    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        self.forward_target().is_some()
    }

    /// Where Back goes: the most recent remembered folder that still exists
    /// and is not the one shown.
    #[must_use]
    pub fn back_target(&self) -> Option<&[usize]> {
        self.history_target(&self.back)
    }

    /// Where Forward goes.
    #[must_use]
    pub fn forward_target(&self) -> Option<&[usize]> {
        self.history_target(&self.forward)
    }

    fn history_target<'a>(&self, stack: &'a [Vec<usize>]) -> Option<&'a [usize]> {
        stack
            .iter()
            .rev()
            .find(|path| **path != self.zoom && self.is_folder(path))
            .map(Vec::as_slice)
    }

    /// A folder's name and size for hints, such as `Projects (62.7 Mb)`;
    /// the scan root goes by its full path.
    #[must_use]
    pub fn folder_label(&self, path: &[usize]) -> Option<String> {
        let scanned = self.scanned.as_ref()?;
        let node = scanned.tree.node_at(path)?;
        let name = if path.is_empty() {
            scanned.root.display().to_string()
        } else {
            node.name().to_owned()
        };
        Some(format!("{name} ({})", pretty_bytes(node.size())))
    }

    /// Back to the folder shown before, like a browser's Back.
    pub fn go_back(&mut self) {
        while let Some(path) = self.back.pop() {
            if path != self.zoom && self.is_folder(&path) {
                let left = std::mem::replace(&mut self.zoom, path);
                self.forward.push(left);
                return;
            }
        }
    }

    /// Forward again to where Back came from.
    pub fn go_forward(&mut self) {
        while let Some(path) = self.forward.pop() {
            if path != self.zoom && self.is_folder(&path) {
                let left = std::mem::replace(&mut self.zoom, path);
                self.back.push(left);
                return;
            }
        }
    }

    #[must_use]
    pub fn can_zoom_in(&self) -> bool {
        self.zoom_in_target().is_some()
    }

    fn zoom_in_target(&self) -> Option<Vec<usize>> {
        let scanned = self.scanned.as_ref()?;
        zoom_in_target(&scanned.tree, &self.zoom, self.selected.as_deref())
    }

    pub fn zoom_in(&mut self) {
        if let Some(path) = self.zoom_in_target()
            && self.navigate(path)
        {
            self.unlock_wheel_if_reached();
        }
    }

    /// Up one level, marking the folder just left so it stays highlighted
    /// without locking subsequent wheel-up gestures back into it.
    pub fn zoom_out(&mut self) {
        if let Some((_, parent)) = self.zoom.split_last() {
            let parent = parent.to_vec();
            self.selected = Some(self.zoom.clone());
            self.selection_locks_wheel = false;
            self.navigate(parent);
        }
    }

    /// The status line for a pointer over a tile whose double-click opens
    /// `open` (an index path below the zoomed folder; empty for the zoomed
    /// folder itself): what a double-click and a scroll up would open.
    #[must_use]
    pub fn zoom_hint(&self, open: &[usize]) -> Option<String> {
        self.zoom_hint_with_anchor(open, WheelHintAnchor::None)
    }

    /// Like [`Self::zoom_hint`], accounting for an active gesture constraint
    /// (`anchor`) so the scroll-up hint matches what continuing the gesture
    /// will actually open.
    #[must_use]
    pub fn zoom_hint_with_anchor(
        &self,
        open: &[usize],
        anchor: WheelHintAnchor<'_>,
    ) -> Option<String> {
        let scanned = self.scanned.as_ref()?;
        let describe = |relative: &[usize]| {
            let mut path = self.zoom.clone();
            path.extend_from_slice(relative);
            let node = scanned.tree.node_at(&path)?;
            Some(format!("{} ({})", node.name(), pretty_bytes(node.size())))
        };
        let open_folder_selected = self.selected.as_deref() == Some(self.zoom.as_slice());
        let unlock_hint = if self.is_scanning() {
            "Shift+Esc to unlock wheel zoom"
        } else {
            "Esc to unlock wheel zoom"
        };
        let target = self.wheel_zoom_target();
        match target {
            WheelZoomTarget::SelectedReached => {
                if let Some(deep) = (!open.is_empty()).then(|| describe(open)).flatten() {
                    return Some(format!("{unlock_hint}; double-click to open {deep}."));
                }
                Some(if open_folder_selected {
                    format!("{unlock_hint} (current folder selected).")
                } else {
                    format!("{unlock_hint} (selected file in current folder).")
                })
            }
            WheelZoomTarget::SelectedStep(_) | WheelZoomTarget::Unselected
                if anchor == WheelHintAnchor::Stopped =>
            {
                (!open.is_empty())
                    .then(|| describe(open).map(|deep| format!("Double-click to open {deep}.")))
                    .flatten()
            }
            WheelZoomTarget::SelectedStep(next) => {
                let Some(&first) = open.first() else {
                    let selected = self.folder_label(&next)?;
                    return Some(format!("Scroll up to open selected {selected}."));
                };
                let deep = describe(open)?;
                if open.len() == 1
                    && next.len() == self.zoom.len() + 1
                    && next.last() == Some(&first)
                {
                    return Some(format!("Double-click or scroll up to open {deep}."));
                }
                let selected = self.folder_label(&next)?;
                Some(format!(
                    "Double-click to open {deep}; scroll up to open selected {selected}."
                ))
            }
            WheelZoomTarget::Unselected => {
                let Some(&first) = open.first() else {
                    let WheelHintAnchor::Folder(anchor) = anchor else {
                        return None;
                    };
                    if anchor.len() > self.zoom.len() && anchor.starts_with(&self.zoom) {
                        let mut next = self.zoom.clone();
                        next.push(anchor[self.zoom.len()]);
                        let label = self.folder_label(&next)?;
                        return Some(format!("Scroll up to open {label}."));
                    }
                    return None;
                };
                let deep = describe(open)?;
                if let WheelHintAnchor::Folder(anchor) = anchor {
                    if anchor.len() > self.zoom.len() && anchor.starts_with(&self.zoom) {
                        let next_child = anchor[self.zoom.len()];
                        if open.len() == 1 && next_child == first {
                            return Some(format!("Double-click or scroll up to open {deep}."));
                        }
                        let mut next = self.zoom.clone();
                        next.push(next_child);
                        let near = self.folder_label(&next)?;
                        return Some(format!(
                            "Double-click to open {deep}; scroll up to open {near}."
                        ));
                    }
                    return Some(format!("Double-click to open {deep}."));
                }
                if open.len() == 1 {
                    return Some(format!("Double-click or scroll up to open {deep}."));
                }
                let near = describe(&[first])?;
                Some(format!(
                    "Double-click to open {deep}; scroll up to open {near}."
                ))
            }
        }
    }

    /// Hover text for a group tile: `count` small items (`folders` of them
    /// folders, the biggest at child index `largest`) totalling `bytes`,
    /// inside `folder` (relative to the zoomed folder; empty for the zoomed
    /// folder itself).
    #[must_use]
    pub fn group_tooltip(
        &self,
        folder: &[usize],
        count: u32,
        bytes: u64,
        folders: u32,
        largest: u32,
    ) -> (String, String) {
        let files = count.saturating_sub(folders);
        let what = match (folders, files) {
            (0, _) => "files",
            (_, 0) => "folders",
            _ => "items",
        };
        let title = format!("{} small {what}", format::group_digits(u64::from(count)));
        let mut body = format!("{}\n{}", exact_bytes(bytes), pretty_bytes(bytes));
        if folders > 0 && files > 0 {
            body.push_str(&format!(
                "\n{} folders and {} files",
                format::group_digits(u64::from(folders)),
                format::group_digits(u64::from(files))
            ));
        }
        let mut path = self.zoom.clone();
        path.extend_from_slice(folder);
        let holder = self.scanned.as_ref().and_then(|s| s.tree.node_at(&path));
        if let Some(biggest) = holder.and_then(|holder| holder.child(largest as usize)) {
            body.push_str(&format!(
                "\nLargest: {} ({})",
                biggest.name(),
                pretty_bytes(biggest.size())
            ));
        }
        body.push_str("\nEach is too small to draw on its own");
        match holder.filter(|_| !folder.is_empty()) {
            Some(node) => body.push_str(&format!(
                " here.\nDouble-click to open {}, where they get more room.",
                node.name()
            )),
            None => body.push_str(" at this size; Setup > Detailed shows more of them."),
        }
        (title, body)
    }

    /// The status line after moving the selection with the keyboard.
    #[must_use]
    pub fn selection_line(&self) -> Option<String> {
        let path = self.selected.as_ref()?;
        let node = self.scanned.as_ref()?.tree.node_at(path)?;
        let kind = if node.is_dir() { "folder" } else { "file" };
        Some(format!(
            "Selected {kind} {}: {} ({}).",
            node.name(),
            pretty_bytes(node.size()),
            exact_bytes(node.size())
        ))
    }

    /// Decide what Delete does with the selection.
    pub fn delete_request(&mut self) -> DeleteRequest {
        let Some(node_path) = self.selected.clone().filter(|path| !path.is_empty()) else {
            self.status = String::from("Nothing selected.");
            return DeleteRequest::Refused;
        };
        if self.trash.is_some() {
            self.status = String::from("Still moving the last item to the Recycle Bin.");
            return DeleteRequest::Refused;
        }
        if self.stale_since.is_some() {
            self.status =
                String::from("This map is the last scan; delete once the fresh scan is in.");
            return DeleteRequest::Refused;
        }
        let size = self
            .scanned
            .as_ref()
            .and_then(|scanned| scanned.tree.node_at(&node_path))
            .map(|node| node.size());
        let (Some(fs_path), Some(size)) = (self.fs_path(&node_path), size) else {
            return DeleteRequest::Refused;
        };
        if self.settings.confirm_before_delete {
            return DeleteRequest::Confirm {
                node_path,
                fs_path,
                size,
                generation: self.generation,
            };
        }
        self.delete(&node_path);
        if self.trash.is_some() {
            DeleteRequest::Started
        } else {
            DeleteRequest::Refused
        }
    }

    /// Delete after a yes to [`DeleteRequest::Confirm`]. While the question
    /// was open, a scan or an earlier delete may have finished and changed
    /// what `node_path` points at; then nothing is deleted.
    pub fn delete_confirmed(&mut self, node_path: &[usize], generation: u64) -> bool {
        if generation != self.generation {
            self.status = String::from("The map changed while asking; select the item again.");
            return false;
        }
        self.delete(node_path);
        self.trash.is_some()
    }

    /// Move a node's file or folder to the Recycle Bin (never a permanent
    /// delete) on a worker thread; [`Self::poll`] takes it off the map.
    pub fn delete(&mut self, node_path: &[usize]) {
        if self.stale_since.is_some() {
            self.status =
                String::from("This map is the last scan; delete once the fresh scan is in.");
            return;
        }
        if self.trash.is_some() || node_path.is_empty() {
            return;
        }
        let Some(fs_path) = self.fs_path(node_path) else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let worker_path = fs_path.clone();
        let verify_volume = if self.volume_identity.is_some() || self.mount_probe.is_some() {
            let (Some(identify), Some(vol)) = (
                self.volume_identity.as_ref().map(Arc::clone),
                self.scanned_volume.clone(),
            ) else {
                self.status =
                    String::from("Could not verify the scanned volume; reload before deleting.");
                return;
            };
            Some((identify, vol))
        } else {
            None
        };
        thread::spawn(move || {
            if let Some((identify, expected)) = verify_volume {
                let verified = identify(&worker_path).is_some_and(|(actual_mount, actual_id)| {
                    mounts_equal(&actual_mount, &expected.mount) && actual_id == expected.volume_id
                });
                if !verified {
                    let _ = tx.send(Err(String::from("the volume was removed or replaced")));
                    return;
                }
            }
            let outcome = trash::delete(&worker_path).map_err(|err| err.to_string());
            let _ = tx.send(outcome);
        });
        self.status = format!("Moving {} to the Recycle Bin …", fs_path.display());
        self.trash = Some(TrashJob {
            node_path: node_path.to_vec(),
            fs_path,
            generation: self.generation,
            rx,
            outcome: None,
        });
    }

    fn poll_trash(&mut self) -> bool {
        let Some(job) = &mut self.trash else {
            return false;
        };
        if job.outcome.is_none() {
            job.outcome = match job.rx.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(String::from("the delete worker stopped")))
                }
            };
        }
        // The cache writer may still hold the tree; try again next poll.
        let still_current = job.generation == self.generation;
        let tree_busy = self
            .scanned
            .as_mut()
            .is_some_and(|scanned| Arc::get_mut(&mut scanned.tree).is_none());
        if still_current && tree_busy && matches!(job.outcome, Some(Ok(()))) {
            return false;
        }
        if let Some(mut job) = self.trash.take()
            && let Some(outcome) = job.outcome.take()
        {
            self.finish_delete(&job, outcome);
        }
        true
    }

    /// Finish a Recycle Bin move: take the node out of the tree, subtract it
    /// from every folder above it and from the totals, and keep the zoom —
    /// no rescan. A move that finishes after a rescan started changes
    /// nothing; the new scan already sees the disk as it is.
    fn finish_delete(&mut self, job: &TrashJob, outcome: Result<(), String>) {
        if let Err(err) = outcome {
            self.status = format!(
                "Could not move {} to the Recycle Bin: {err}",
                job.fs_path.display()
            );
            return;
        }
        let still_current = job.generation == self.generation;
        let removed = match self.scanned.as_mut() {
            Some(scanned) if still_current => {
                let removed =
                    Arc::get_mut(&mut scanned.tree).and_then(|tree| tree.remove_at(&job.node_path));
                if let Some(node) = &removed {
                    scanned.stats.forget(node);
                }
                removed
            }
            _ => None,
        };
        let Some(removed) = removed else {
            self.status = format!("Moved {} to the Recycle Bin.", job.fs_path.display());
            return;
        };
        let parent = &job.node_path[..job.node_path.len() - 1];
        let adjust = |path: &[usize]| {
            tree::adjust_after_removal(path, &job.node_path).unwrap_or_else(|| parent.to_vec())
        };
        self.zoom = adjust(&self.zoom);
        for path in self.back.iter_mut().chain(self.forward.iter_mut()) {
            *path = adjust(path);
        }
        self.selected = None;
        self.selection_locks_wheel = false;
        self.generation += 1;
        self.status = format!(
            "Moved {} ({}) to the Recycle Bin; the space is freed when the bin is emptied.",
            job.fs_path.display(),
            pretty_bytes(removed.size)
        );
        // Freeing a large subtree takes a moment; keep it off the caller.
        thread::spawn(move || drop(removed));
    }

    /// Window title: the target, with its drive's totals.
    #[must_use]
    pub fn title(&self) -> String {
        match self.target.as_ref() {
            Some(target) => match self.drive_of(target) {
                Some(drive) => format!(
                    "{} - {} Total - {} Free - Topos",
                    target.display(),
                    pretty_bytes(drive.total_bytes),
                    pretty_bytes(drive.free_bytes)
                ),
                None => format!("{} - Topos", target.display()),
            },
            None => String::from("Topos"),
        }
    }

    /// Counts for the status bar, once a scan is on screen.
    #[must_use]
    pub fn totals_line(&self) -> Option<String> {
        let stats = self.scanned.as_ref()?.stats;
        Some(format!(
            "Files: {}   Folders: {}   Links: {}   Unreadable: {}",
            group_digits(stats.files),
            group_digits(stats.folders),
            group_digits(stats.links),
            group_digits(stats.skipped)
        ))
    }

    /// The zoomed folder's ancestry, scan root first: each name with the
    /// index path that zooms back to it.
    #[must_use]
    pub fn breadcrumb(&self) -> Vec<(String, Vec<usize>)> {
        let Some(scanned) = &self.scanned else {
            return Vec::new();
        };
        let mut crumbs = vec![(scanned.root.display().to_string(), Vec::new())];
        let names = scanned.tree.names_along(&self.zoom).unwrap_or_default();
        for (depth, name) in names.into_iter().enumerate() {
            crumbs.push((name.to_owned(), self.zoom[..=depth].to_vec()));
        }
        crumbs
    }

    /// Hover text for the node at `relative` (an index path below the zoomed
    /// folder), or for the free-space tile when `relative` is `None`.
    #[must_use]
    pub fn tooltip(&self, relative: Option<&[usize]>) -> (String, String) {
        let Some(relative) = relative else {
            let free = self.free_space_tile().unwrap_or(0);
            return (
                String::from("Free space"),
                format!("{}\n{}", exact_bytes(free), pretty_bytes(free)),
            );
        };
        let mut path = self.zoom.clone();
        path.extend_from_slice(relative);
        let node = self
            .scanned
            .as_ref()
            .and_then(|scanned| scanned.tree.node_at(&path));
        tooltip_text(node, self.fs_path(&path).as_deref())
    }

    /// Whether the map and window draw dark: the Appearance choice, with
    /// System following Windows.
    #[must_use]
    pub fn dark(&self) -> bool {
        self.settings.appearance.is_dark(self.system_dark)
    }

    /// The key for a map `width` × `height` pixels at `scale`, with caption
    /// lines `line` pixels high; `None` before a scan is on screen.
    #[must_use]
    pub fn view_key(&self, width: u32, height: u32, scale: f32, line: u32) -> Option<ViewKey> {
        self.scanned.as_ref()?;
        Some(ViewKey {
            generation: self.generation,
            zoom: self.zoom.clone(),
            width,
            height,
            scale,
            line,
            free_space: self.free_space_tile(),
            by_type: self.settings.color_by_type,
            density: self.settings.density,
            dark: self.dark(),
        })
    }

    /// Lay out and paint the map for `key`.
    #[must_use]
    pub fn build_view(&self, key: ViewKey) -> Option<(View, Frame)> {
        let scanned = self.scanned.as_ref()?;
        let visible = scanned.tree.node_at(&key.zoom)?;
        let drive = self.drive_of(&scanned.root);
        Some(view::build(visible, key, drive, &scanned.stats))
    }
}

/// Where Zoom In goes from `zoom`: into the selected folder (or the selected
/// file's folder) when it lies below the view; otherwise into the largest
/// folder in view. `None` when there is nowhere deeper to go.
#[must_use]
pub fn zoom_in_target(
    tree: &Tree,
    zoom: &[usize],
    selected: Option<&[usize]>,
) -> Option<Vec<usize>> {
    let from_selection = selected.and_then(|selected| {
        let node = tree.node_at(selected)?;
        let folder = if node.is_dir() {
            selected
        } else {
            &selected[..selected.len().checked_sub(1)?]
        };
        (folder.len() > zoom.len() && folder.starts_with(zoom)).then(|| folder.to_vec())
    });
    from_selection.or_else(|| {
        let visible = tree.node_at(zoom)?;
        let (index, _) = visible
            .children()
            .enumerate()
            .filter(|(_, child)| child.is_dir())
            .max_by_key(|(_, child)| child.size())?;
        let mut path = zoom.to_vec();
        path.push(index);
        Some(path)
    })
}

/// Read a drive's cached scan on its own thread: the header, then the tree.
fn read_cache(file: PathBuf, root: String) -> Receiver<Cached> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name(String::from("topos-cache-read"))
        .stack_size(TREE_STACK_BYTES)
        .spawn(move || {
            let started = Instant::now();
            let Ok(header) = cache::load_header(&file) else {
                return;
            };
            if header.root != root || tx.send(Cached::Header(header)).is_err() {
                return;
            }
            if let Ok((header, tree)) = cache::load(&file, &root) {
                let _ = tx.send(Cached::Tree(header, tree, started.elapsed()));
            }
        });
    // No thread, no cache: the scan goes on as if there were none.
    drop(spawned);
    rx
}

/// The share of a scan done, from the files found so far against the files
/// the last scan found: capped at 0.99 while running, since a drive can
/// gain files; `None` without an estimate.
#[must_use]
pub fn share_done(found: u64, expected: Option<u64>) -> Option<f32> {
    let expected = expected.filter(|&expected| expected > 0)?;
    // A share of at most 0.99: well inside f32.
    Some((found as f64 / expected as f64).min(0.99) as f32)
}

/// The share of a scan done and the seconds left, from the files found so
/// far against the files the last scan found: percent capped at 99 while
/// running, and a time once 5% is done. `None` without an estimate.
#[must_use]
pub fn progress(found: u64, expected: Option<u64>, elapsed: f64) -> Option<(u64, Option<u64>)> {
    let expected = expected.filter(|&expected| expected > 0)?;
    let fraction = (found as f64 / expected as f64).min(0.99);
    // In 0..=99 by the clamp above.
    let percent = (fraction * 100.0).floor() as u64;
    let left = (fraction >= 0.05).then(|| (elapsed * (1.0 - fraction) / fraction).ceil() as u64);
    Some((percent, left))
}

/// `path` in `old` carried over to `new` by name: the longest prefix whose
/// names all exist in `new` (folders only when `folders_only`).
fn carry_path(old: &Tree, new: &Tree, path: &[usize], folders_only: bool) -> Vec<usize> {
    let Some(names) = old.names_along(path) else {
        return Vec::new();
    };
    let mut carried = Vec::with_capacity(names.len());
    let mut node = new.root();
    for name in names {
        let Some((index, child)) = node
            .children()
            .enumerate()
            .find(|(_, child)| child.name() == name)
        else {
            break;
        };
        if folders_only && !child.is_dir() {
            break;
        }
        carried.push(index);
        node = child;
    }
    carried
}

/// Hover title and body for a node.
#[must_use]
pub fn tooltip_text(node: Option<NodeRef<'_>>, path: Option<&Path>) -> (String, String) {
    let Some(node) = node else {
        return (String::new(), String::new());
    };
    let mut body = format!(
        "{}\n{}",
        exact_bytes(node.size()),
        pretty_bytes(node.size())
    );
    if let Some(time) = node.modified().and_then(format::local_time) {
        body.push('\n');
        body.push_str(&time);
    }
    if node.unreadable() {
        body.push_str("\nContents could not be read.");
    }
    if let Some(path) = path {
        body.push('\n');
        body.push_str(&path.display().to_string());
    }
    (node.name().to_owned(), body)
}

/// Whether the displayed capacity or free space of one drive changed enough
/// to affect the drive picker, title bar, or free-space tile caption.
fn drive_space_visibly_changed(old: &DriveInfo, new: &DriveInfo) -> bool {
    old.total_bytes != new.total_bytes
        || (old.free_bytes != new.free_bytes
            && (pretty_bytes(old.free_bytes) != pretty_bytes(new.free_bytes)
                || format::percent(old.free_bytes, old.total_bytes)
                    != format::percent(new.free_bytes, new.total_bytes)))
}

/// Component depth of `mount`, used to rank nested mounts strictly deeper than
/// their parents even when case-equivalent Unicode spellings differ in UTF-8
/// byte length (e.g. `C:\ſſſſ\` vs `C:\SSSS\X\`).
fn mount_depth(mount: &str) -> (usize, usize) {
    (Path::new(mount).components().count(), mount.len())
}

/// Whether `path` lies on or under `mount`. Uses component-aware
/// case-insensitive matching on Windows so differently cased folder mounts
/// (e.g. `C:\Data\` vs `C:\data\photos`) still match their mount instead of
/// falling back to the parent drive.
fn path_on_mount(path: &Path, mount: &str) -> bool {
    if cfg!(windows) {
        path_starts_with_components_ignore_case(path, Path::new(mount))
    } else {
        path.starts_with(mount)
    }
}

fn path_starts_with_components_ignore_case(path: &Path, mount: &Path) -> bool {
    let mut path_it = path.components();
    for mc in mount.components() {
        let Some(pc) = path_it.next() else {
            return false;
        };
        if mc == pc {
            continue;
        }
        if std::mem::discriminant(&mc) != std::mem::discriminant(&pc) {
            return false;
        }
        if !eq_ntfs_case_insensitive(
            &mc.as_os_str().to_string_lossy(),
            &pc.as_os_str().to_string_lossy(),
        ) {
            return false;
        }
    }
    true
}

/// Whether two mount-point strings refer to the same mount under Windows NTFS
/// BMP-only single-code-unit uppercase equivalence (matching `$UpCase`).
#[must_use]
pub fn mounts_equal(a: &str, b: &str) -> bool {
    eq_ntfs_case_insensitive(a, b)
}

/// Non-expanding BMP-only single-scalar uppercase comparison approximating
/// Windows NTFS `$UpCase` (so `'σ'` and `'ς'` both match `'Σ'`, `'é'` matches
/// `'É'`, `'ß'` does not expand to `"SS"`, and supplementary-plane characters
/// whose UTF-16 surrogate pairs NTFS cannot fold stay distinct).
fn eq_ntfs_case_insensitive(a: &str, b: &str) -> bool {
    let mut a_chars = a.chars();
    let mut b_chars = b.chars();
    loop {
        match (a_chars.next(), b_chars.next()) {
            (Some(ac), Some(bc)) => {
                if ac != bc && ntfs_upcase(ac) != ntfs_upcase(bc) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn ntfs_upcase(c: char) -> char {
    if c.len_utf16() != 1 {
        return c;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) if u.len_utf16() == 1 => u,
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Node;
    use std::fs;
    use std::time::Duration;

    /// A fresh, empty directory for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("topos-session-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Poll until the running scan finishes.
    fn finish_scan(session: &mut Session) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// root/{big/{a.bin 300, b.bin 100}, small/{c.bin 50}, top.bin 10}
    fn scanned_session(name: &str) -> (Session, PathBuf) {
        let dir = temp_dir(name);
        fs::create_dir_all(dir.join("big")).unwrap();
        fs::create_dir_all(dir.join("small")).unwrap();
        fs::write(dir.join("big").join("a.bin"), vec![0u8; 300]).unwrap();
        fs::write(dir.join("big").join("b.bin"), vec![0u8; 100]).unwrap();
        fs::write(dir.join("small").join("c.bin"), vec![0u8; 50]).unwrap();
        fs::write(dir.join("top.bin"), vec![0u8; 10]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);
        (session, dir)
    }

    fn nav_tree() -> Tree {
        Tree::from(Node::dir(
            "root",
            vec![
                Node::dir(
                    "big",
                    vec![
                        Node::dir("inner", vec![Node::file("x", 5, None)], None),
                        Node::file("y", 1, None),
                    ],
                    None,
                ),
                Node::dir("small", vec![Node::file("z", 2, None)], None),
                Node::file("loose", 1, None),
            ],
            None,
        ))
    }

    #[test]
    fn zoom_in_prefers_the_selection_then_the_largest_folder() {
        let tree = nav_tree();
        assert_eq!(zoom_in_target(&tree, &[], None), Some(vec![0]));
        assert_eq!(zoom_in_target(&tree, &[], Some(&[1])), Some(vec![1]));
        // A selected file zooms to its folder.
        assert_eq!(zoom_in_target(&tree, &[], Some(&[1, 0])), Some(vec![1]));
        // A selection outside the view falls back to the largest folder.
        assert_eq!(zoom_in_target(&tree, &[0], Some(&[1])), Some(vec![0, 0]));
        // A file at the top has no folder below the view.
        assert_eq!(zoom_in_target(&tree, &[], Some(&[2])), Some(vec![0]));
        assert_eq!(zoom_in_target(&tree, &[0, 0], None), None);
    }

    #[test]
    fn a_scan_fills_the_session() {
        let (session, dir) = scanned_session("scan");
        let scanned = session.scanned().unwrap();
        assert_eq!(scanned.root, dir);
        assert_eq!(scanned.stats.files, 4);
        assert_eq!(scanned.tree.root().size(), 460);
        assert!(session.status().starts_with("Scanned "));
        assert!(!session.busy());
        assert_eq!(session.generation(), 2, "one bump to start, one to show");
        let crumbs = session.breadcrumb();
        assert_eq!(crumbs, vec![(dir.display().to_string(), Vec::new())]);
        assert_eq!(
            session.totals_line().unwrap(),
            "Files: 4   Folders: 3   Links: 0   Unreadable: 0",
            "the scan root counts as a folder"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zooming_follows_folders_and_marks_the_way_back() {
        let (mut session, dir) = scanned_session("zoom");
        // Children sort by size: big (400), small (50), top.bin (10).
        session.zoom_to(vec![2]);
        assert!(session.zoom().is_empty(), "a file is not a zoom target");
        session.zoom_in();
        assert_eq!(session.zoom(), &[0]);
        let crumbs = session.breadcrumb();
        assert_eq!(crumbs[1], (String::from("big"), vec![0]));
        session.zoom_out();
        assert!(session.zoom().is_empty());
        assert_eq!(session.selected(), Some(&[0][..]));
        session.select(Some(vec![9, 9]));
        assert_eq!(session.selected(), None, "no such node");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deletes_ask_first_by_default() {
        let (mut session, dir) = scanned_session("ask");
        assert_eq!(session.delete_request(), DeleteRequest::Refused);
        assert_eq!(session.status(), "Nothing selected.");
        session.select(Some(vec![1]));
        let generation = session.generation();
        assert_eq!(
            session.delete_request(),
            DeleteRequest::Confirm {
                node_path: vec![1],
                fs_path: dir.join("small"),
                size: 50,
                generation,
            }
        );
        assert!(!session.is_deleting(), "nothing moves before a yes");
        assert!(dir.join("small").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_yes_to_an_old_question_deletes_nothing() {
        let (mut session, dir) = scanned_session("stale");
        session.select(Some(vec![1]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected a question");
        };
        // A rescan finishes while the question is open.
        session.reload();
        finish_scan(&mut session);
        assert!(!session.delete_confirmed(&node_path, generation));
        assert!(!session.is_deleting());
        assert!(session.status().contains("changed"));
        assert!(dir.join("small").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_finished_delete_takes_the_node_off_the_map() {
        let (mut session, dir) = scanned_session("finish");
        session.zoom_to(vec![0]);
        session.select(Some(vec![0, 0]));
        let generation = session.generation();
        let (_tx, rx) = mpsc::channel();
        let job = TrashJob {
            node_path: vec![0, 0],
            fs_path: dir.join("big").join("a.bin"),
            generation,
            rx,
            outcome: None,
        };
        session.finish_delete(&job, Ok(()));
        let scanned = session.scanned().unwrap();
        assert_eq!(scanned.tree.root().size(), 160);
        assert_eq!(scanned.tree.node_at(&[0]).unwrap().size(), 100);
        assert_eq!(scanned.stats.files, 3);
        assert_eq!(session.zoom(), &[0]);
        assert_eq!(session.selected(), None);
        assert!(session.generation() > generation);
        assert!(session.status().starts_with("Moved "));

        // A move that finishes after a rescan started changes nothing.
        let stale = TrashJob {
            node_path: vec![0, 0],
            fs_path: dir.join("big").join("b.bin"),
            generation,
            rx: mpsc::channel().1,
            outcome: None,
        };
        session.finish_delete(&stale, Ok(()));
        assert_eq!(session.scanned().unwrap().tree.root().size(), 160);

        // A failed move keeps the node and says why.
        let failed = TrashJob {
            node_path: vec![0, 0],
            fs_path: dir.join("big").join("b.bin"),
            generation: session.generation(),
            rx: mpsc::channel().1,
            outcome: None,
        };
        session.finish_delete(&failed, Err(String::from("in use")));
        assert_eq!(session.scanned().unwrap().tree.root().size(), 160);
        assert!(session.status().ends_with("in use"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_the_zoomed_folder_zooms_to_its_parent() {
        let (mut session, dir) = scanned_session("parent");
        session.zoom_to(vec![1]);
        let job = TrashJob {
            node_path: vec![1],
            fs_path: dir.join("small"),
            generation: session.generation(),
            rx: mpsc::channel().1,
            outcome: None,
        };
        session.finish_delete(&job, Ok(()));
        assert!(session.zoom().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_view_follows_the_zoom_and_settings() {
        let (mut session, dir) = scanned_session("view");
        let key = session.view_key(400, 300, 1.0, 14).unwrap();
        assert_eq!(key.free_space, None, "a folder scan has no free space");
        let (view, frame) = session.build_view(key.clone()).unwrap();
        assert_eq!((frame.width(), frame.height()), (400, 300));
        assert!(!view.tiles.is_empty());
        session.settings.color_by_type = true;
        assert_ne!(session.view_key(400, 300, 1.0, 14).unwrap(), key);
        // Dark follows Windows under System, and a fixed choice overrides it.
        assert!(!session.view_key(400, 300, 1.0, 14).unwrap().dark);
        session.system_dark = true;
        assert!(session.view_key(400, 300, 1.0, 14).unwrap().dark);
        session.settings.appearance = crate::theme::Appearance::Light;
        assert!(!session.dark());
        session.settings.appearance = crate::theme::Appearance::Dark;
        session.system_dark = false;
        assert!(session.dark());
        session.settings.appearance = crate::theme::Appearance::System;
        session.zoom_to(vec![0]);
        let zoomed = session.view_key(400, 300, 1.0, 14).unwrap();
        assert_eq!(zoomed.zoom, vec![0]);
        let (view, _) = session.build_view(zoomed).unwrap();
        assert_eq!(view.tiles.len(), 2, "a.bin and b.bin");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn back_and_forward_walk_where_the_map_has_been() {
        // root = [big = [a.bin, b.bin], small = [c.bin], top.bin]
        let (mut session, dir) = scanned_session("history");
        assert!(!session.can_go_back() && !session.can_go_forward());
        session.zoom_to(vec![0]);
        session.zoom_to(vec![1]);
        assert_eq!(session.zoom(), [1]);
        session.go_back();
        assert_eq!(session.zoom(), [0]);
        session.go_back();
        assert!(session.zoom().is_empty());
        assert!(!session.can_go_back());
        assert_eq!(session.forward_target(), Some(&[0][..]));
        session.go_forward();
        assert_eq!(session.zoom(), [0]);
        assert_eq!(session.back_target(), Some(&[][..]));
        assert_eq!(session.forward_target(), Some(&[1][..]));
        // A new step drops what Forward had, and Back undoes a zoom out.
        session.zoom_out();
        assert!(session.zoom().is_empty());
        assert!(!session.can_go_forward());
        session.go_back();
        assert_eq!(session.zoom(), [0]);
        // Files and the folder already shown add nothing to Back.
        let before = session.back.len();
        session.zoom_to(vec![0]);
        session.zoom_to(vec![2]);
        session.zoom_to(vec![0, 0]);
        assert_eq!(session.back.len(), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn history_follows_a_rescan_and_ends_with_the_target() {
        let (mut session, dir) = scanned_session("history-rescan");
        session.zoom_to(vec![0]);
        session.zoom_to(vec![1]);
        session.reload();
        finish_scan(&mut session);
        assert_eq!(session.zoom(), [1]);
        session.go_back();
        assert_eq!(session.zoom(), [0], "carried over by name");
        let other = temp_dir("history-other");
        session.start_scan(other.clone());
        finish_scan(&mut session);
        assert!(!session.can_go_back() && !session.can_go_forward());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn scrolling_up_goes_one_level_toward_the_pointer() {
        let (mut session, dir) = scanned_session("toward");
        // Over b.bin inside big: into big, not further.
        session.zoom_toward(&[0, 1]);
        assert_eq!(session.zoom(), [0]);
        // Over a file directly in view: nowhere to go.
        session.zoom_toward(&[0]);
        session.zoom_toward(&[]);
        assert_eq!(session.zoom(), [0]);
        assert!(session.can_go_back());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hints_name_what_a_double_click_and_a_scroll_open() {
        let dir = temp_dir("hint");
        fs::create_dir_all(dir.join("outer").join("inner")).unwrap();
        fs::write(dir.join("outer").join("inner").join("f.bin"), vec![0u8; 64]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);
        assert_eq!(session.zoom_hint(&[]), None, "the folder on the map");
        let near = session.zoom_hint(&[0]).unwrap();
        assert!(
            near.starts_with("Double-click or scroll up to open outer ("),
            "{near}"
        );
        let deep = session.zoom_hint(&[0, 0]).unwrap();
        assert!(deep.starts_with("Double-click to open inner ("), "{deep}");
        assert!(deep.contains("; scroll up to open outer ("), "{deep}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn groups_and_keyboard_selections_describe_themselves() {
        let (mut session, dir) = scanned_session("describe");
        // root = [big = [a.bin, b.bin], small = [c.bin], top.bin]
        let (title, body) = session.group_tooltip(&[0], 2, 1234, 0, 1);
        assert_eq!(title, "2 small files");
        assert!(body.starts_with("1,234 bytes\n"), "{body}");
        assert!(body.contains("\nLargest: b.bin ("), "{body}");
        assert!(body.contains("Double-click to open big"), "{body}");
        let (title, body) = session.group_tooltip(&[], 1500, 9, 500, 0);
        assert_eq!(title, "1,500 small items");
        assert!(body.contains("500 folders and 1,000 files"), "{body}");
        assert!(body.contains("Largest: big ("), "{body}");
        assert!(
            body.ends_with("Setup > Detailed shows more of them."),
            "{body}"
        );
        assert_eq!(session.selection_line(), None);
        let root_label = session.folder_label(&[]).unwrap();
        assert!(
            root_label.starts_with(&dir.display().to_string()),
            "{root_label}"
        );
        assert!(session.folder_label(&[0]).unwrap().starts_with("big ("));
        assert_eq!(session.folder_label(&[9]), None);
        session.select(Some(vec![0, 0]));
        let line = session.selection_line().unwrap();
        assert!(line.starts_with("Selected file a.bin: "), "{line}");
        session.select(Some(vec![1]));
        assert!(
            session
                .selection_line()
                .unwrap()
                .starts_with("Selected folder small: ")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn titles_and_tooltips_describe_the_target() {
        let (session, dir) = scanned_session("title");
        assert_eq!(session.title(), format!("{} - Topos", dir.display()));
        let (title, body) = session.tooltip(Some(&[0]));
        assert_eq!(title, "big");
        assert!(body.starts_with("400 bytes\n"));
        assert!(body.ends_with(&dir.join("big").display().to_string()));
        let (free, _) = session.tooltip(None);
        assert_eq!(free, "Free space");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stopped_scan_leaves_nothing_on_screen() {
        let dir = temp_dir("stop");
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        session.stop_scan();
        assert!(!session.busy());
        assert!(session.scanned().is_none());
        assert!(session.status().starts_with("Stopped scanning"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_folders_say_so_in_tooltips() {
        let mut node = Node::dir("System Volume Information", Vec::new(), None);
        node.unreadable = true;
        let tree = Tree::from(Node::dir("root", vec![node], None));
        let (_, body) = tooltip_text(tree.node_at(&[0]), None);
        assert!(body.contains("could not be read"));
    }

    #[test]
    fn drives_are_matched_by_longest_mount() {
        let drives = vec![
            DriveInfo {
                mount: String::from("/"),
                total_bytes: 10,
                free_bytes: 5,
            },
            DriveInfo {
                mount: String::from("/mnt/data"),
                total_bytes: 20,
                free_bytes: 7,
            },
        ];
        let session = Session {
            drives,
            target: None,
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status: String::new(),
            cache_dir: None,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: None,
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        };
        assert_eq!(
            session.drive_of(Path::new("/mnt/data/x")).unwrap().mount,
            "/mnt/data"
        );
        assert_eq!(session.drive_of(Path::new("/home")).unwrap().mount, "/");
        assert!(!session.target_is_drive(), "no target");
        let session = Session {
            target: Some(PathBuf::from("/mnt/data")),
            ..session
        };
        assert!(session.target_is_drive());
        let session = Session {
            target: Some(PathBuf::from("/mnt/data/photos")),
            ..session
        };
        assert!(
            !session.target_is_drive(),
            "a folder has no free space tile"
        );
    }

    #[test]
    fn the_share_done_is_capped_and_needs_an_estimate() {
        assert_eq!(share_done(50, Some(200)), Some(0.25));
        assert_eq!(share_done(500, Some(200)), Some(0.99));
        assert_eq!(share_done(5, None), None);
        assert_eq!(share_done(5, Some(0)), None);
    }

    #[test]
    fn activity_follows_the_scan() {
        let dir = temp_dir("activity");
        fs::write(dir.join("f.bin"), vec![0u8; 10]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        assert!(matches!(
            session.activity(),
            Some(Activity::Scanning { done: None })
        ));
        finish_scan(&mut session);
        assert_eq!(session.activity(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn progress_is_estimated_from_the_last_scan() {
        assert_eq!(progress(10, None, 1.0), None);
        assert_eq!(progress(10, Some(0), 1.0), None);
        assert_eq!(progress(0, Some(100), 1.0), Some((0, None)));
        assert_eq!(progress(50, Some(100), 2.0), Some((50, Some(2))));
        assert_eq!(progress(25, Some(100), 1.0), Some((25, Some(3))));
        // More files than last time: still running, so never 100%.
        assert_eq!(progress(150, Some(100), 3.0).map(|p| p.0), Some(99));
    }

    #[test]
    fn paths_carry_over_by_name() {
        let old = Tree::from(Node::dir(
            "r",
            vec![
                Node::dir("a", vec![Node::file("x", 2, None)], None),
                Node::dir("b", vec![Node::file("y", 1, None)], None),
            ],
            None,
        ));
        // `b` grew past `a`, so the order flipped; `x` is gone.
        let new = Tree::from(Node::dir(
            "r",
            vec![
                Node::dir("b", vec![Node::file("y", 9, None)], None),
                Node::dir("a", Vec::new(), None),
            ],
            None,
        ));
        assert_eq!(carry_path(&old, &new, &[1, 0], false), vec![0, 0]);
        assert_eq!(carry_path(&old, &new, &[0, 0], false), vec![1]);
        assert_eq!(
            carry_path(&old, &new, &[1, 0], true),
            vec![0],
            "y is a file"
        );
        assert!(carry_path(&old, &new, &[7], false).is_empty());
    }

    /// A session whose only "drive" is `dir`, caching into `cache`.
    fn drive_session(dir: &Path, cache: &Path) -> Session {
        let drives = vec![DriveInfo {
            mount: dir.to_string_lossy().into_owned(),
            total_bytes: 1 << 30,
            free_bytes: 1 << 20,
        }];
        Session::new(Some(dir.to_path_buf()), drives, Some(cache.to_path_buf()))
    }

    #[test]
    fn the_last_scan_shows_until_the_fresh_one_lands() {
        let (_, dir) = scanned_session("cached");
        let cache_dir = temp_dir("cached-store");
        let file = cache::file_for(&cache_dir, &dir);

        // First run: scan, then the cache is written in the background.
        let mut first = drive_session(&dir, &cache_dir);
        finish_scan(&mut first);
        let deadline = Instant::now() + Duration::from_secs(20);
        while cache::load(&file, &dir.to_string_lossy()).is_err() {
            assert!(Instant::now() < deadline, "cache was not written");
            thread::sleep(Duration::from_millis(5));
        }
        drop(first);

        // Second run: show the cached map before taking the scan result.
        fs::write(dir.join("big").join("new.bin"), vec![0u8; 40]).unwrap();
        let mut second = drive_session(&dir, &cache_dir);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !second.poll_cache() {
            assert!(Instant::now() < deadline, "cache was not read");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(second.is_scanning());
        assert!(second.stale_since().is_some());
        assert_eq!(second.scanned().unwrap().tree.root().size(), 460);
        assert!(
            second
                .progress_line()
                .unwrap()
                .contains("showing the scan from")
        );
        second.zoom_to(vec![0]);
        second.select(Some(vec![0, 0]));
        assert!(!second.can_delete(), "no deletes from an old map");
        assert_eq!(second.delete_request(), DeleteRequest::Refused);

        // The fresh scan replaces it; the zoom and selection follow by name.
        finish_scan(&mut second);
        assert!(second.stale_since().is_none());
        assert_eq!(second.scanned().unwrap().tree.root().size(), 500);
        assert_eq!(second.zoom(), &[0]);
        assert_eq!(second.selected(), Some(&[0, 0][..]));
        assert!(second.can_delete());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&cache_dir).unwrap();
    }

    #[test]
    fn reload_keeps_the_map_until_the_new_scan() {
        let (mut session, dir) = scanned_session("reload");
        session.zoom_to(vec![0]);
        session.reload();
        assert!(
            session.scanned().is_some(),
            "the map stays during the rescan"
        );
        assert!(session.stale_since().is_some());
        assert!(session.progress_line().unwrap().contains('%'));
        finish_scan(&mut session);
        assert!(session.stale_since().is_none());
        assert_eq!(session.zoom(), &[0]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_delete_waits_for_the_cache_writer_to_let_go() {
        let (mut session, dir) = scanned_session("wait");
        session.select(Some(vec![2]));
        let held = Arc::clone(&session.scanned().unwrap().tree);
        session.trash = Some(TrashJob {
            node_path: vec![2],
            fs_path: dir.join("top.bin"),
            generation: session.generation(),
            rx: mpsc::channel().1,
            outcome: Some(Ok(())),
        });
        assert!(!session.poll_trash(), "tree still shared");
        assert!(session.is_deleting());
        drop(held);
        assert!(session.poll_trash());
        assert!(!session.is_deleting());
        assert_eq!(session.scanned().unwrap().tree.root().size(), 450);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn update_drives_tracks_visible_changes_and_guards_empty_results() {
        let gib: u64 = 1 << 30;
        let drives = vec![DriveInfo {
            mount: String::from("/"),
            total_bytes: 500 * gib,
            free_bytes: 100 * gib,
        }];
        let mut session = Session {
            drives,
            target: Some(PathBuf::from("/")),
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status: String::new(),
            cache_dir: None,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: None,
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        };
        assert!(session.title().contains("100.0 Gb Free"));

        // An explicit full refresh updates exact bytes and reports the change so
        // map layout and exact tooltips always stay in sync with drives().
        assert!(session.update_drives(vec![DriveInfo {
            mount: String::from("/"),
            total_bytes: 500 * gib,
            free_bytes: 100 * gib + 4096,
        }]));
        assert_eq!(session.drives()[0].free_bytes, 100 * gib + 4096);
        assert!(!session.update_drives(vec![DriveInfo {
            mount: String::from("/"),
            total_bytes: 500 * gib,
            free_bytes: 100 * gib + 4096,
        }]));

        // Clearing 10 GiB updates drives() and title().
        assert!(session.update_drives(vec![DriveInfo {
            mount: String::from("/"),
            total_bytes: 500 * gib,
            free_bytes: 110 * gib,
        }]));
        assert!(session.title().contains("110.0 Gb Free"));

        // Mounting a second drive is reported as a change.
        assert!(session.update_drives(vec![
            DriveInfo {
                mount: String::from("/"),
                total_bytes: 500 * gib,
                free_bytes: 110 * gib,
            },
            DriveInfo {
                mount: String::from("/mnt/usb"),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            },
        ]));
        assert_eq!(session.drives().len(), 2);

        // Removing the last listed drive clears stale entries.
        assert!(session.update_drives(Vec::new()));
        assert!(session.drives().is_empty());
        assert!(!session.update_drives(Vec::new()));
    }

    #[test]
    fn update_drive_space_updates_only_matching_mount() {
        let gib: u64 = 1 << 30;
        let mut session = Session {
            drives: vec![
                DriveInfo {
                    mount: String::from("C:\\"),
                    total_bytes: 500 * gib,
                    free_bytes: 50 * gib,
                },
                DriveInfo {
                    mount: String::from("D:\\"),
                    total_bytes: 1000 * gib,
                    free_bytes: 200 * gib,
                },
            ],
            target: Some(PathBuf::from("C:\\")),
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status: String::new(),
            cache_dir: None,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: None,
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        };
        assert!(!session.update_drive_space(DriveInfo {
            mount: String::from("Z:\\"),
            total_bytes: 10 * gib,
            free_bytes: 5 * gib,
        }));
        // Periodic visible-only check ignores 8 KiB background OS jitter so
        // drives() and the cached treemap stay in exact lockstep.
        let now = Instant::now();
        assert!(!session.update_drive_space_window(
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 50 * gib + 8192,
            },
            None,
            now,
            now,
            true,
            false,
            true,
        ));
        assert_eq!(session.drives()[0].free_bytes, 50 * gib);

        assert!(session.update_drive_space(DriveInfo {
            mount: String::from("C:\\"),
            total_bytes: 500 * gib,
            free_bytes: 75 * gib,
        }));
        assert_eq!(session.drives()[0].free_bytes, 75 * gib);
        assert_eq!(session.drives()[1].free_bytes, 200 * gib);
    }

    #[test]
    fn active_drive_refresh_runs_independently_and_merges_by_sample_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (all_started_tx, all_started_rx) = mpsc::channel::<()>();
        let (all_gate_tx, all_gate_rx) = mpsc::channel::<()>();
        let all_calls = Arc::new(AtomicUsize::new(0));
        let worker_all_calls = Arc::clone(&all_calls);
        let gib: u64 = 1 << 30;
        let mut session = Session {
            drives: vec![
                DriveInfo {
                    mount: String::from("C:\\"),
                    total_bytes: 500 * gib,
                    free_bytes: 40 * gib,
                },
                DriveInfo {
                    mount: String::from("D:\\"),
                    total_bytes: 500 * gib,
                    free_bytes: 100 * gib,
                },
            ],
            target: Some(PathBuf::from("C:\\")),
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status: String::new(),
            cache_dir: None,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: DriveWorker::spawn("test-all", coalesce_all, move || {
                Some(move |()| {
                    let started_at = Instant::now();
                    let n = worker_all_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        let _ = all_started_tx.send(());
                        // Simulate stalling on another volume after sampling C:\ = 40 GiB.
                        let _ = all_gate_rx.recv();
                        return AllDrivesSample {
                            started_at,
                            finished_at: Instant::now(),
                            drives: vec![
                                DriveInfo {
                                    mount: String::from("C:\\"),
                                    total_bytes: 500 * gib,
                                    free_bytes: 40 * gib,
                                },
                                DriveInfo {
                                    mount: String::from("D:\\"),
                                    total_bytes: 500 * gib,
                                    free_bytes: 120 * gib,
                                },
                            ],
                        };
                    }
                    AllDrivesSample {
                        started_at,
                        finished_at: Instant::now(),
                        drives: vec![
                            DriveInfo {
                                mount: String::from("C:\\"),
                                total_bytes: 500 * gib,
                                free_bytes: 95 * gib,
                            },
                            DriveInfo {
                                mount: String::from("D:\\"),
                                total_bytes: 500 * gib,
                                free_bytes: 120 * gib,
                            },
                        ],
                    }
                })
            }),
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        };
        let mount_calls = Arc::new(AtomicUsize::new(0));
        let worker_mount_calls = Arc::clone(&mount_calls);
        session.set_mount_probe(move |mount| {
            let n = worker_mount_calls.fetch_add(1, Ordering::SeqCst);
            let free = if n == 0 { 70 * gib } else { 85 * gib };
            MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 500 * gib,
                    free_bytes: free,
                },
                volume_id: None,
            }
        });

        // Start a stalled full enumeration (started at t0).
        session.refresh_drives();
        all_started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(session.busy());
        assert!(session.is_refreshing_drives());
        assert!(!session.has_fast_work());

        // While full enumeration is blocked, the active target drive refreshes
        // independently at t1 > t0.
        session.refresh_target_drive_space();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.drives()[0].free_bytes != 70 * gib {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "active-drive refresh stalled behind full enumeration"
            );
            thread::sleep(Duration::from_millis(5));
        }

        // Opening the drive menu while a full refresh is already running queues
        // a fresh follow-up snapshot and respects its timeout without hanging.
        assert!(!session.refresh_drives_and_wait(Duration::from_millis(10)));

        // Release the stalled full refresh (window [t0, t_end] overlaps t1):
        // D:\ updates to 120 GiB, C:\ does not revert to 40 GiB, overlap triggers
        // a direct re-probe, and the queued menu refresh updates C:\ to 95 GiB.
        all_gate_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "full drive refresh did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[1].free_bytes, 120 * gib);
        assert_eq!(
            all_calls.load(Ordering::SeqCst),
            2,
            "stalled All plus queued menu follow-up"
        );
        assert!(
            mount_calls.load(Ordering::SeqCst) >= 2,
            "overlapping mount was re-probed"
        );
        assert!(
            session.drives()[0].free_bytes == 85 * gib
                || session.drives()[0].free_bytes == 95 * gib,
            "C:\\ resolved to a post-overlap reading, never stale 40 GiB"
        );
    }

    #[test]
    fn mount_probe_works_for_newly_added_drives_and_ignores_probe_failures() {
        let gib: u64 = 1 << 30;
        let mut session = Session::new(None, Vec::new(), None);
        assert_eq!(session.status(), "No drives found.");
        session.set_mount_probe(move |mount| {
            if mount == "E:\\" {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 48 * gib,
                    },
                    volume_id: None,
                }
            } else {
                MountProbeResult::Failed
            }
        });

        // A drive plugged in after startup is immediately refreshable via the
        // direct mount probe without needing a prior worker sync.
        assert!(session.update_drives(vec![DriveInfo {
            mount: String::from("E:\\"),
            total_bytes: 64 * gib,
            free_bytes: 32 * gib,
        }]));
        assert_eq!(session.status(), "Pick a drive to scan.");
        session.target = Some(PathBuf::from("E:\\"));
        session.refresh_target_drive_space();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "mount probe did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[0].free_bytes, 48 * gib);

        // Switching to a mount where the probe fails (returns None) never
        // overwrites existing values.
        assert!(session.update_drives(vec![
            DriveInfo {
                mount: String::from("E:\\"),
                total_bytes: 64 * gib,
                free_bytes: 48 * gib,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 20 * gib,
            },
        ]));
        session.target = Some(PathBuf::from("F:\\"));
        session.refresh_target_drive_space();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "failed mount probe did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[1].free_bytes, 20 * gib);

        // A full refresh where one volume's storage query failed (total_bytes == 0)
        // preserves the existing measurement while still updating healthy drives.
        assert!(session.update_drives(vec![
            DriveInfo {
                mount: String::from("E:\\"),
                total_bytes: 0,
                free_bytes: 0,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 30 * gib,
            },
        ]));
        assert_eq!(session.drives()[0].total_bytes, 64 * gib);
        assert_eq!(session.drives()[0].free_bytes, 48 * gib);
        assert_eq!(session.drives()[1].free_bytes, 30 * gib);
    }

    #[test]
    fn unchanged_active_probe_still_advances_sample_time() {
        let gib: u64 = 1 << 30;
        let t0 = Instant::now();
        let mut session = Session::new(None, Vec::new(), None);
        assert!(session.update_drives_sample(AllDrivesSample {
            started_at: t0,
            finished_at: t0,
            drives: vec![DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 80 * gib,
            }],
        }));
        // An active-drive probe at t2 sees the same 80 GiB (no redraw needed),
        // yet advances C:\'s sample timestamp past an older in-flight t1 sample.
        let t1 = t0 + Duration::from_millis(1);
        let t2 = t0 + Duration::from_millis(2);
        assert!(!session.update_drive_space_window(
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 80 * gib,
            },
            None,
            t2,
            t2,
            true,
            false,
            true,
        ));
        // Older full refresh from t1 must not overwrite C:\ with stale 60 GiB.
        assert!(!session.update_drives_sample(AllDrivesSample {
            started_at: t1,
            finished_at: t1,
            drives: vec![DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 60 * gib,
            }],
        }));
        assert_eq!(session.drives()[0].free_bytes, 80 * gib);
    }

    #[test]
    fn switching_away_from_a_stalled_drive_updates_the_new_drive_independently() {
        use std::sync::Mutex;
        let (stall_tx, stall_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let stall_rx = Mutex::new(stall_rx);
        let gib: u64 = 1 << 30;
        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 50 * gib,
            },
            DriveInfo {
                mount: String::from("E:\\"),
                total_bytes: 128 * gib,
                free_bytes: 10 * gib,
            },
        ]);
        session.set_mount_probe(move |mount| {
            if mount == "E:\\" {
                let _ = started_tx.send(());
                let _ = stall_rx.lock().unwrap().recv();
                return MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 128 * gib,
                        free_bytes: 12 * gib,
                    },
                    volume_id: None,
                };
            }
            MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 500 * gib,
                    free_bytes: 90 * gib,
                },
                volume_id: None,
            }
        });

        // Start a stalled probe on E:\.
        session.target = Some(PathBuf::from("E:\\"));
        session.refresh_target_drive_space();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Switch target to healthy C:\ while E:\ is still blocked: C:\ updates immediately.
        session.target = Some(PathBuf::from("C:\\"));
        session.refresh_target_drive_space();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.drives()[0].free_bytes != 90 * gib {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "healthy C:\\ stalled behind blocked E:\\"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.mount_pool.as_ref().unwrap().slots.len(), 2);

        // Once E:\ unblocks, extra idle workers are reaped back down to one.
        stall_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "stalled E:\\ did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[1].free_bytes, 12 * gib);
        assert_eq!(session.mount_pool.as_ref().unwrap().slots.len(), 1);
    }

    #[test]
    fn overlapping_samples_reprobe_symmetrically_when_full_arrives_first() {
        let gib: u64 = 1 << 30;
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(2);
        let t2 = t0 + Duration::from_millis(4);
        let mut session = Session::new(None, Vec::new(), None);
        session.set_mount_probe(move |mount| MountProbeResult::Available {
            drive: DriveInfo {
                mount: mount.to_owned(),
                total_bytes: 500 * gib,
                free_bytes: 99 * gib,
            },
            volume_id: None,
        });
        // Full enumeration spans [t0, t2] and is delivered FIRST.
        assert!(session.update_drives_sample(AllDrivesSample {
            started_at: t0,
            finished_at: t2,
            drives: vec![DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 85 * gib,
            }],
        }));
        // Per-mount sample taken at t1 inside [t0, t2] arrives SECOND with a
        // conflicting value: must NOT overwrite with potentially older 70 GiB,
        // and must trigger a post-overlap re-probe that resolves to 99 GiB.
        assert!(!session.update_drive_space_window(
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 70 * gib,
            },
            None,
            t1,
            t1,
            false,
            false,
            true,
        ));
        assert_eq!(session.drives()[0].free_bytes, 85 * gib);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "overlap re-probe did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[0].free_bytes, 99 * gib);
    }

    #[test]
    fn mount_discovery_finds_new_drives_while_another_volume_stalls() {
        use std::sync::Mutex;
        let (stall_tx, stall_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let stall_rx = Mutex::new(stall_rx);
        let gib: u64 = 1 << 30;
        let discovered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
            String::from("C:\\"),
            String::from("E:\\"),
            String::from("G:\\"),
        ]));
        let discover_list = Arc::clone(&discovered);
        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 50 * gib,
            },
            DriveInfo {
                mount: String::from("E:\\"),
                total_bytes: 128 * gib,
                free_bytes: 10 * gib,
            },
        ]);
        session.set_mount_discover(move |_| discover_list.lock().unwrap().clone());
        session.set_mount_probe(move |mount| match mount {
            "E:\\" => {
                let _ = started_tx.send(());
                let _ = stall_rx.lock().unwrap().recv();
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 128 * gib,
                        free_bytes: 15 * gib,
                    },
                    volume_id: None,
                }
            }
            "C:\\" => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 500 * gib,
                    free_bytes: 90 * gib,
                },
                volume_id: None,
            },
            "F:\\" => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 256 * gib,
                    free_bytes: 200 * gib,
                },
                volume_id: None,
            },
            // G:\ simulates an empty removable card reader (no media).
            _ => MountProbeResult::Unavailable,
        });

        // Start a refresh where E:\ stalls; wait until E:\ is blocked.
        session.refresh_drives();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Plug in healthy F:\ while E:\ is still stalled, then open the drive menu.
        discovered.lock().unwrap().push(String::from("F:\\"));
        let changed = session.refresh_drives_and_wait(Duration::from_millis(50));
        assert!(changed);
        // C:\ updated to 90 GiB, newly plugged F:\ appeared with 200 GiB,
        // E:\ stayed listed with its prior 10 GiB, and empty G:\ was never inserted.
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\", "E:\\", "F:\\"]);
        assert_eq!(session.drives()[0].free_bytes, 90 * gib);
        assert_eq!(session.drives()[1].free_bytes, 10 * gib);
        assert_eq!(session.drives()[2].free_bytes, 200 * gib);

        // Unblock E:\ (and its queued follow-up) and verify removing F:\ prunes it cleanly.
        drop(stall_tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "stalled E:\\ did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        discovered.lock().unwrap().retain(|m| m != "F:\\");
        assert!(session.refresh_drives_and_wait(Duration::from_millis(50)));
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\", "E:\\"]);
    }

    #[test]
    fn async_refresh_drives_populates_and_clears_busy() {
        let mut session = Session {
            drives: Vec::new(),
            target: None,
            scan: None,
            trash: None,
            scanned: None,
            generation: 0,
            zoom: Vec::new(),
            selected: None,
            selection_locks_wheel: false,
            settings: Settings::default(),
            system_dark: false,
            status: String::from("No drives found."),
            cache_dir: None,
            cached: None,
            stale_since: None,
            cache_read_in: None,
            expected_files: None,
            back: Vec::new(),
            forward: Vec::new(),
            all_drives_refresh: None,
            supplemental_refresh: None,
            mount_pool: None,
            mount_probe: None,
            mount_discover: None,
            supplemental_mounts: None,
            volume_identity: None,
            discovered_mounts: None,
            mount_removed_at: HashMap::new(),
            drive_volume_id: HashMap::new(),
            scanned_volume: None,
            scanned_started_at: None,
            drive_sampled_at: HashMap::new(),
        };
        session.refresh_drives();
        assert!(session.busy());
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "drive refresh did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!session.drives().is_empty());
        assert_eq!(session.status(), "Pick a drive to scan.");
    }

    #[test]
    fn stale_probe_cannot_reinsert_drive_removed_by_rediscovery() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let discovered = Arc::new(Mutex::new(vec![String::from("C:\\"), String::from("F:\\")]));
        let discover_list = Arc::clone(&discovered);
        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 30 * gib,
            },
        ]);
        session.set_mount_discover(move |_| discover_list.lock().unwrap().clone());
        session.set_mount_probe(move |mount| {
            let res = if mount == "F:\\" {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 32 * gib,
                    },
                    volume_id: None,
                }
            } else {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 500 * gib,
                        free_bytes: 100 * gib,
                    },
                    volume_id: None,
                }
            };
            if mount == "F:\\" {
                let _ = done_tx.send(());
            }
            res
        });

        // Probe F:\ before it is unplugged, letting the result sit uncollected
        // in the mount pool channel.
        assert!(!session.refresh_drives());
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Unplug F:\ and rediscover BEFORE polling the queued probe result:
        // refresh_drives() immediately reports that a drive was pruned so an
        // idle UI repaints right away.
        discovered.lock().unwrap().retain(|m| m != "F:\\");
        assert!(session.refresh_drives());
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, "C:\\");

        // Drain all in-flight probe results (including F:\'s earlier success):
        // F:\ must NOT be re-inserted.
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "mount pool did not drain");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, "C:\\");
    }

    #[test]
    fn unavailable_probe_removes_ejected_media_and_transient_failure_keeps_it() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let card_state = Arc::new(Mutex::new(Some(40 * gib)));
        let probe_state = Arc::clone(&card_state);
        let transient_fail = Arc::new(Mutex::new(false));
        let probe_fail = Arc::clone(&transient_fail);

        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 40 * gib,
            },
        ]);
        // Reader retains letter F:\ even when the SD card is ejected.
        session.set_mount_discover(|_| vec![String::from("C:\\"), String::from("F:\\")]);
        session.set_mount_probe(move |mount| {
            if mount == "C:\\" {
                return MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 500 * gib,
                        free_bytes: 100 * gib,
                    },
                    volume_id: None,
                };
            }
            if *probe_fail.lock().unwrap() {
                return MountProbeResult::Failed;
            }
            match *probe_state.lock().unwrap() {
                Some(free) => MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: free,
                    },
                    volume_id: None,
                },
                None => MountProbeResult::Unavailable,
            }
        });

        // Transient failure preserves the previously known reading for F:\.
        *transient_fail.lock().unwrap() = true;
        assert!(!session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert_eq!(session.drives().len(), 2);
        assert_eq!(session.drives()[1].free_bytes, 40 * gib);

        // Ejecting the SD card (Unavailable) removes F:\ even though discovery
        // still reports the reader's drive letter.
        *transient_fail.lock().unwrap() = false;
        *card_state.lock().unwrap() = None;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, "C:\\");

        // Inserting a new SD card brings F:\ back with its new free space.
        thread::sleep(Duration::from_millis(2));
        *card_state.lock().unwrap() = Some(55 * gib);
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert_eq!(session.drives().len(), 2);
        assert_eq!(session.drives()[1].mount, "F:\\");
        assert_eq!(session.drives()[1].free_bytes, 55 * gib);
    }

    #[test]
    fn supplemental_discovery_adds_and_prunes_folder_mounts() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let folder_mounted = Arc::new(Mutex::new(false));
        let enum_folder = Arc::clone(&folder_mounted);
        let probe_folder = Arc::clone(&folder_mounted);

        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![DriveInfo {
            mount: String::from("C:\\"),
            total_bytes: 500 * gib,
            free_bytes: 100 * gib,
        }]);
        // Fast discovery reports drive letters and passes known non-letter
        // folder mounts through without touching the filesystem on the UI
        // thread; the mount pool validates them off-thread.
        session.set_mount_discover(move |known| {
            let mut out = vec![String::from("C:\\")];
            for mount in known {
                if mount != "C:\\" && !out.contains(mount) {
                    out.push(mount.clone());
                }
            }
            out.sort();
            out
        });
        session.set_mount_probe(move |mount| match mount {
            "C:\\" => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 500 * gib,
                    free_bytes: 100 * gib,
                },
                volume_id: None,
            },
            "C:\\mnt\\data\\" if *probe_folder.lock().unwrap() => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 200 * gib,
                    free_bytes: 150 * gib,
                },
                volume_id: None,
            },
            _ => MountProbeResult::Unavailable,
        });
        session.set_supplemental_mounts(move || {
            let mut list = vec![String::from("C:\\")];
            if *enum_folder.lock().unwrap() {
                list.push(String::from("C:\\mnt\\data\\"));
            }
            list
        });

        // Initial refresh sees only C:\.
        assert!(!session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert_eq!(session.drives().len(), 1);

        // Mounting a volume into C:\mnt\data\ after startup is picked up by
        // supplemental discovery and validated off-thread by the mount pool.
        *folder_mounted.lock().unwrap() = true;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\", "C:\\mnt\\data\\"]);
        assert_eq!(session.drives()[1].free_bytes, 150 * gib);

        // Unmounting C:\mnt\data\ is caught off-thread on the next probe
        // (even a periodic target probe) and removes it without reading C:\.
        *folder_mounted.lock().unwrap() = false;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\"]);
    }

    #[test]
    fn removing_active_drive_invalidates_scan_and_pending_deletes() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("remove-active");
        fs::write(dir.join("photo.jpg"), vec![0_u8; 4096]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let present = Arc::new(Mutex::new(true));
        let probe_present = Arc::clone(&present);
        let probe_mount = mount.clone();
        let discover_mount = mount.clone();

        let mut session = Session::new(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        session.set_mount_discover(move |_| vec![discover_mount.clone()]);
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount && *probe_present.lock().unwrap() {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 32 * gib,
                    },
                    volume_id: Some(0x1111_2222),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(session.scanned().is_some());
        session.select(Some(vec![0]));
        assert!(session.can_delete());

        // Ask for delete confirmation (captures the current map generation).
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };

        // Eject the active media: the scan, target, and selection are cleared
        // and generation advances so the pending confirmation cannot delete on
        // a replacement volume reusing the same path.
        *present.lock().unwrap() = false;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert!(session.drives().is_empty());
        assert!(session.scanned().is_none());
        assert!(session.target().is_none());
        assert!(session.selected().is_none());
        assert!(!session.can_delete());
        assert_ne!(session.generation(), generation);
        assert!(!session.delete_confirmed(&node_path, generation));
        assert_eq!(
            session.status(),
            "The map changed while asking; select the item again."
        );
        assert!(dir.join("photo.jpg").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_full_refresh_rejects_pre_ejection_snapshot() {
        let gib: u64 = 1 << 30;
        let t0 = Instant::now();
        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            },
        ]);
        // Direct mount probe without a discovery hook (fallback full-refresh mode).
        session.set_mount_probe(move |mount| {
            if mount == "F:\\" {
                MountProbeResult::Unavailable
            } else {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 500 * gib,
                        free_bytes: 100 * gib,
                    },
                    volume_id: None,
                }
            }
        });

        // Wait briefly so t0 precedes the ejection probe.
        thread::sleep(Duration::from_millis(2));
        session.target = Some(PathBuf::from("F:\\"));
        session.refresh_target_drive_space();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "ejection probe did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, "C:\\");
        assert!(session.target().is_none());

        // Delayed full snapshot sampled at t0 (before ejection) must not put F:\
        // back in the picker.
        assert!(!session.update_drives_sample(AllDrivesSample {
            started_at: t0,
            finished_at: t0,
            drives: vec![
                DriveInfo {
                    mount: String::from("C:\\"),
                    total_bytes: 500 * gib,
                    free_bytes: 100 * gib,
                },
                DriveInfo {
                    mount: String::from("F:\\"),
                    total_bytes: 64 * gib,
                    free_bytes: 32 * gib,
                },
            ],
        }));
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, "C:\\");
    }

    #[test]
    fn volume_identity_change_invalidates_active_scan_and_pending_deletes() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("volume-replace");
        fs::write(dir.join("file.bin"), vec![0_u8; 4096]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let serial = Arc::new(Mutex::new(0xAAAA_0001_u32));
        let probe_serial = Arc::clone(&serial);
        let probe_mount = mount.clone();
        let discover_mount = mount.clone();

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        session.set_mount_discover(move |_| vec![discover_mount.clone()]);
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                let id = *probe_serial.lock().unwrap();
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: if id == 0xAAAA_0001 {
                            32 * gib
                        } else {
                            50 * gib
                        },
                    },
                    volume_id: Some(id),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        // Record initial volume identity for the scanned mount.
        session.refresh_drives_and_wait(Duration::from_millis(100));
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };

        // Swap replacement media on the same drive letter without ever seeing
        // Unavailable: the changed volume serial invalidates the old map and
        // pending delete confirmation while keeping the replacement drive listed.
        thread::sleep(Duration::from_millis(2));
        *serial.lock().unwrap() = 0xBBBB_0002;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].free_bytes, 50 * gib);
        assert!(session.scanned().is_none());
        assert!(session.target().is_none());
        assert!(!session.delete_confirmed(&node_path, generation));
        assert!(dir.join("file.bin").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_unavailable_does_not_discard_newer_arrival_probe() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let (unavail_tx, unavail_rx) = mpsc::channel::<()>();
        let card_present = Arc::new(Mutex::new(false));
        let probe_present = Arc::clone(&card_present);

        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![DriveInfo {
            mount: String::from("C:\\"),
            total_bytes: 500 * gib,
            free_bytes: 100 * gib,
        }]);
        session.set_mount_discover(|_| vec![String::from("C:\\"), String::from("F:\\")]);
        session.set_mount_probe(move |mount| {
            if mount == "C:\\" {
                return MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 500 * gib,
                        free_bytes: 100 * gib,
                    },
                    volume_id: None,
                };
            }
            if *probe_present.lock().unwrap() {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 48 * gib,
                    },
                    volume_id: Some(0x5555),
                }
            } else {
                let _ = unavail_tx.send(());
                MountProbeResult::Unavailable
            }
        });

        // Enqueue an Unavailable probe for empty reader F:\ and let its result
        // sit uncollected in MountPool.
        session.refresh_drives();
        unavail_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Insert a card and rediscover BEFORE polling the earlier Unavailable:
        // the newer Available probe must not be discarded by the older Unavailable.
        thread::sleep(Duration::from_millis(2));
        *card_present.lock().unwrap() = true;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(100)));
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\", "F:\\"]);
        assert_eq!(session.drives()[1].free_bytes, 48 * gib);
    }

    #[test]
    fn fallback_full_refresh_preserves_drive_confirmed_after_snapshot_started() {
        let gib: u64 = 1 << 30;
        let t0 = Instant::now();
        thread::sleep(Duration::from_millis(2));
        let t1 = Instant::now();
        thread::sleep(Duration::from_millis(2));
        let t2 = Instant::now();
        thread::sleep(Duration::from_millis(2));

        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            },
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            },
        ]);
        session.target = Some(PathBuf::from("F:\\"));
        session.set_mount_probe(move |mount| MountProbeResult::Available {
            drive: DriveInfo {
                mount: mount.to_owned(),
                total_bytes: 64 * gib,
                free_bytes: 40 * gib,
            },
            volume_id: None,
        });
        // Direct probe confirms F:\ is present at t1.
        assert!(session.update_drive_space_window(
            DriveInfo {
                mount: String::from("F:\\"),
                total_bytes: 64 * gib,
                free_bytes: 36 * gib,
            },
            None,
            t1,
            t1,
            false,
            false,
            false,
        ));

        // Delayed full snapshot spanning [t0, t2] misses F:\ while overlapping t1:
        // F:\ and its active target must be preserved and re-probed directly.
        assert!(!session.update_drives_sample(AllDrivesSample {
            started_at: t0,
            finished_at: t2,
            drives: vec![DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            }],
        }));
        assert_eq!(session.drives().len(), 2);
        assert_eq!(session.target(), Some(Path::new("F:\\")));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "re-probe did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives().len(), 2);
        assert_eq!(session.drives()[1].free_bytes, 40 * gib);
        assert_eq!(session.target(), Some(Path::new("F:\\")));
    }

    #[test]
    fn delete_refuses_when_volume_is_swapped_before_probe_runs() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("delete-swap-guard");
        fs::write(dir.join("keep.txt"), vec![0_u8; 2048]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let serial = Arc::new(Mutex::new(0x1111_0001_u32));
        let probe_serial = Arc::clone(&serial);
        let probe_mount = mount.clone();

        let mut session = Session::new(
            None,
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        let id_serial = Arc::clone(&serial);
        let id_mount = mount.clone();
        session.set_volume_identity(move |_| Some((id_mount.clone(), *id_serial.lock().unwrap())));
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 32 * gib,
                    },
                    volume_id: Some(*probe_serial.lock().unwrap()),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_scan(dir.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };

        // Swap replacement media BEFORE any drive refresh probe runs, then
        // confirm the pending delete: the worker verifies the volume identity
        // before calling trash::delete and refuses to touch the file.
        *serial.lock().unwrap() = 0x2222_0002;
        assert!(session.delete_confirmed(&node_path, generation));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_deleting() {
            session.poll();
            assert!(Instant::now() < deadline, "delete guard did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(dir.join("keep.txt").exists());
        assert!(session.status().contains("removed or replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_mount_discovered_while_lettered_drive_stalls() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let (stall_tx, stall_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let stall_rx = Mutex::new(stall_rx);

        let mut session = Session::new(None, Vec::new(), None);
        session.update_drives(vec![
            DriveInfo {
                mount: String::from("C:\\"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            },
            DriveInfo {
                mount: String::from("E:\\"),
                total_bytes: 128 * gib,
                free_bytes: 10 * gib,
            },
        ]);
        session.set_mount_discover(|known| {
            let mut out = vec![String::from("C:\\"), String::from("E:\\")];
            for mount in known {
                if mount != "C:\\" && mount != "E:\\" && !out.contains(mount) {
                    out.push(mount.clone());
                }
            }
            out.sort();
            out
        });
        session.set_mount_probe(move |mount| match mount {
            "E:\\" => {
                let _ = started_tx.send(());
                let _ = stall_rx.lock().unwrap().recv();
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 128 * gib,
                        free_bytes: 12 * gib,
                    },
                    volume_id: None,
                }
            }
            "C:\\" => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 500 * gib,
                    free_bytes: 100 * gib,
                },
                volume_id: None,
            },
            "C:\\mnt\\data\\" => MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 200 * gib,
                    free_bytes: 150 * gib,
                },
                volume_id: None,
            },
            _ => MountProbeResult::Unavailable,
        });
        session.set_supplemental_mounts(|| {
            thread::sleep(Duration::from_millis(15));
            vec![
                String::from("C:\\"),
                String::from("C:\\mnt\\data\\"),
                String::from("E:\\"),
            ]
        });

        // Open drive picker while E:\ stalls: supplemental discovery finishes
        // mid-wait and C:\mnt\data\ is queued and probed within the menu budget.
        let changed = session.refresh_drives_and_wait(Duration::from_millis(90));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(changed);
        let mounts: Vec<&str> = session.drives().iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, vec!["C:\\", "C:\\mnt\\data\\", "E:\\"]);
        assert_eq!(session.drives()[1].free_bytes, 150 * gib);

        drop(stall_tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "stalled E:\\ did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn paused_session_binds_initial_scan_volume_via_resolver() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("resolver-bind");
        let sub = dir.join("photos");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("pic.jpg"), vec![0_u8; 2048]).unwrap();
        let folder_mount = format!("{}/", dir.display());
        let serial = Arc::new(Mutex::new(0xDEAD_0001_u32));
        let probe_serial = Arc::clone(&serial);
        let expected_mount = folder_mount.clone();
        let resolved_mount = folder_mount.clone();

        // Simulate a differently-cased path inside a folder mount where lexical
        // `drive_of` would match a parent volume (`/`), while `volume_resolver`
        // resolves to the actual folder mount.
        let mut session = Session::new_paused(
            Some(sub.clone()),
            vec![DriveInfo {
                mount: String::from("/"),
                total_bytes: 500 * gib,
                free_bytes: 100 * gib,
            }],
            None,
        );
        let id_serial = Arc::clone(&serial);
        session.set_volume_identity(move |_| {
            Some((resolved_mount.clone(), *id_serial.lock().unwrap()))
        });
        // Even if root free-space probing fails, volume identity still binds the scan.
        session.set_mount_probe(move |mount| {
            if mount == expected_mount {
                MountProbeResult::Failed
            } else {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 500 * gib,
                        free_bytes: 100 * gib,
                    },
                    volume_id: Some(0xCCCC_CCCC),
                }
            }
        });
        let _ = probe_serial;
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "initial scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };

        // Swap the folder-mounted volume while parent `/` stays unchanged:
        // delete verification probes the resolved folder mount and refuses.
        *serial.lock().unwrap() = 0xBEEF_0002;
        assert!(session.delete_confirmed(&node_path, generation));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_deleting() {
            session.poll();
            assert!(Instant::now() < deadline, "delete guard did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sub.join("pic.jpg").exists());
        assert!(session.status().contains("removed or replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn older_probe_with_prior_serial_does_not_invalidate_replacement_scan() {
        let gib: u64 = 1 << 30;
        let dir = temp_dir("older-serial-probe");
        fs::write(dir.join("new.txt"), vec![0_u8; 1024]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let probe_mount = mount.clone();

        let old_probe_time = Instant::now();
        thread::sleep(Duration::from_millis(2));

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 40 * gib,
                    },
                    volume_id: Some(0x2222_0002),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "replacement scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(session.scanned().is_some());

        // Deliver a stale probe sampled BEFORE the replacement scan started
        // carrying the old card's serial: it must be ignored without clearing
        // the valid replacement scan.
        assert!(!session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: old_probe_time,
            finished_at: old_probe_time,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 * gib,
                    free_bytes: 10 * gib,
                },
                volume_id: Some(0x1111_0001),
            },
        }));
        assert!(session.scanned().is_some());
        assert_eq!(session.target(), Some(dir.as_path()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_refuses_when_scan_volume_identity_could_not_be_captured() {
        let dir = temp_dir("unverified-scan-delete");
        fs::write(dir.join("keep.txt"), vec![0_u8; 1024]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount,
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        // Probe fails during scan so the scan has no verified volume identity.
        session.set_mount_probe(|_| MountProbeResult::Failed);
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };
        assert!(!session.delete_confirmed(&node_path, generation));
        assert!(session.status().contains("Could not verify"));
        // Also verify unconfirmed delete refuses cleanly when scan identity is missing.
        session.settings.confirm_before_delete = false;
        assert_eq!(session.delete_request(), DeleteRequest::Refused);
        assert!(!session.is_deleting());
        assert!(session.status().contains("Could not verify"));
        assert!(dir.join("keep.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_refuses_cloned_serial_on_different_mount() {
        use std::sync::Mutex;
        let dir = temp_dir("cloned-serial-delete");
        fs::write(dir.join("keep.txt"), vec![0_u8; 1024]).unwrap();
        let mount_a = dir.to_string_lossy().into_owned();
        let current_mount = Arc::new(Mutex::new(mount_a.clone()));
        let current_mount_cb = Arc::clone(&current_mount);
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount_a,
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        session.settings.confirm_before_delete = false;
        // Same 32-bit serial, but the path now resolves to a different mount.
        session.set_volume_identity(move |_| {
            Some((current_mount_cb.lock().unwrap().clone(), 0x1234_5678))
        });
        session.start_initial_scan();
        finish_scan(&mut session);
        *current_mount.lock().unwrap() = String::from("Z:\\");
        session.select(Some(vec![0]));
        assert_eq!(session.delete_request(), DeleteRequest::Started);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_deleting() {
            session.poll();
            assert!(Instant::now() < deadline, "delete worker did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            dir.join("keep.txt").exists(),
            "cloned-serial mount must not delete"
        );
        assert!(session.status().contains("removed or replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capacity_only_probe_does_not_make_old_serial_contradict_new_scan() {
        let dir = temp_dir("capacity-only-serial-ts");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        // Seed an older serial before the scan starts.
        let old_t = Instant::now();
        session
            .drive_volume_id
            .insert(MountKey::new(&mount), (0xAAAA_0001, old_t));
        thread::sleep(Duration::from_millis(2));
        // Scan captures the replacement volume's new serial.
        let mount_cb = mount.clone();
        session.set_volume_identity(move |_| Some((mount_cb.clone(), 0xBBBB_0002)));
        session.start_initial_scan();
        thread::sleep(Duration::from_millis(2));
        // A later capacity-only probe (`volume_id: None`) advances `drive_sampled_at`
        // without changing `drive_volume_id`'s serial timestamp.
        let cap_t = Instant::now();
        session.update_drive_space_window(
            DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 30 << 30,
            },
            None,
            cap_t,
            cap_t,
            false,
            false,
            false,
        );
        finish_scan(&mut session);
        assert!(
            session.scanned().is_some(),
            "capacity-only probe must not cause valid replacement scan to be rejected"
        );
        assert_eq!(
            session
                .drive_volume_id
                .get(&MountKey::new(&mount))
                .map(|&(id, _)| id),
            Some(0xBBBB_0002)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_replacement_scan_clears_existing_cached_map() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = temp_dir("rejected-scan-clears-map");
        fs::write(dir.join("old.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let (probed_tx, probed_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let mount_cb = mount.clone();
        session.set_volume_identity(move |_| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            if call >= 1 {
                // `probed_at` has already been captured by the reload worker.
                // Signal the test thread and wait until it records the newer
                // contradictory serial before letting the scan complete.
                let _ = probed_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            Some((mount_cb.clone(), 0xAAAA_0001))
        });
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        let old_gen = session.generation();

        // Start a reload (which keeps old map visible), wait until the worker
        // has captured `probed_at`, record a strictly newer different serial,
        // then release the worker.
        session.reload();
        probed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reload worker did not run volume identity callback");
        let newer_t = Instant::now() + Duration::from_millis(1);
        session
            .drive_volume_id
            .insert(MountKey::new(&mount), (0xBBBB_0002, newer_t));
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "reload scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            session.scanned().is_none(),
            "old map must be cleared when replacement scan is rejected"
        );
        assert_ne!(session.generation(), old_gen);
        assert!(session.status().contains("was replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_refuses_in_probe_only_session_without_volume_identity() {
        let dir = temp_dir("probe-only-delete-refused");
        fs::write(dir.join("keep.txt"), vec![0_u8; 1024]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let probe_mount = mount.clone();
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount,
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 << 30,
                        free_bytes: 32 << 30,
                    },
                    volume_id: Some(0x1111_0001),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_initial_scan();
        finish_scan(&mut session);
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };
        assert!(!session.delete_confirmed(&node_path, generation));
        assert!(session.status().contains("Could not verify"));
        session.settings.confirm_before_delete = false;
        assert_eq!(session.delete_request(), DeleteRequest::Refused);
        assert!(!session.is_deleting());
        assert!(dir.join("keep.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_drive_insertion_invalidates_replaced_scanned_volume() {
        let dir = temp_dir("first-insert-invalidates-scan");
        fs::write(dir.join("old.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        let mount_cb = mount.clone();
        session.set_volume_identity(move |_| Some((mount_cb.clone(), 0xAAAA_0001)));
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        assert!(session.drives().is_empty());
        let old_gen = session.generation();

        // First discovery probe for the scanned mount arrives strictly after
        // the scan with a different volume serial: insert the drive AND
        // invalidate the displayed map immediately.
        let t = Instant::now() + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t,
            finished_at: t,
            exact: true,
            allow_insert: true,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 40 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, mount);
        assert!(
            session.scanned().is_none(),
            "first insertion with newer differing serial must invalidate displayed scan"
        );
        assert_ne!(session.generation(), old_gen);
        assert!(session.status().contains("was replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_insertion_preserved_when_overlapping_scan_sample() {
        let dir = temp_dir("discovery-overlap-insert");
        fs::write(dir.join("doc.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let probe_mount = mount.clone();
        let id_mount = mount.clone();
        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        session.set_volume_identity(move |_| Some((id_mount.clone(), 0xAAAA_0001)));
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 << 30,
                        free_bytes: 32 << 30,
                    },
                    volume_id: Some(0xAAAA_0001),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        let probe_start = Instant::now();
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.drives().is_empty());
        assert!(
            session
                .drive_sampled_at
                .contains_key(&MountKey::new(&mount))
        );

        // Deliver a discovery probe (`allow_insert: true`) whose window
        // overlaps `poll_scan`'s `drive_sampled_at` entry with the same serial.
        // Even though the overlapping result is not applied directly, it must
        // enqueue a retry with `allow_insert: true` that inserts the mount.
        let probe_end = Instant::now();
        assert!(!session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: probe_start,
            finished_at: probe_end,
            exact: true,
            allow_insert: true,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.drives().is_empty() {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "overlapping discovery retry did not insert mount"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drives()[0].mount, mount);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_verifies_destination_volume_of_path_being_deleted() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("junction-redirect-delete");
        fs::write(dir.join("item.bin"), vec![0_u8; 1024]).unwrap();
        let orig_mount = format!("{}/", dir.display());
        let redirected = Arc::new(Mutex::new(false));
        let resolve_redirected = Arc::clone(&redirected);
        let orig_for_resolve = orig_mount.clone();
        let orig_for_probe = orig_mount.clone();

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: orig_mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        session.set_volume_identity(move |_| {
            if *resolve_redirected.lock().unwrap() {
                Some((String::from("D:\\"), 0x9999_9999))
            } else {
                Some((orig_for_resolve.clone(), 0x1111_1111))
            }
        });
        session.set_mount_probe(move |mount| {
            if mount == orig_for_probe {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 32 * gib,
                    },
                    volume_id: Some(0x1111_1111),
                }
            } else {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: mount.to_owned(),
                        total_bytes: 128 * gib,
                        free_bytes: 80 * gib,
                    },
                    volume_id: Some(0x9999_9999),
                }
            }
        });
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        session.select(Some(vec![0]));
        let DeleteRequest::Confirm {
            node_path,
            generation,
            ..
        } = session.delete_request()
        else {
            panic!("expected delete confirmation");
        };

        // Redirect the target path (e.g. via junction) to D:\ while the original
        // volume remains mounted: delete resolves the deletion path and refuses.
        *redirected.lock().unwrap() = true;
        assert!(session.delete_confirmed(&node_path, generation));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_deleting() {
            session.poll();
            assert!(Instant::now() < deadline, "delete guard did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(dir.join("item.bin").exists());
        assert!(session.status().contains("removed or replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_on_replacement_volume_is_not_cancelled_by_serial_change() {
        use std::sync::Mutex;
        let gib: u64 = 1 << 30;
        let dir = temp_dir("reload-replacement");
        fs::write(dir.join("doc.txt"), vec![0_u8; 1024]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let serial = Arc::new(Mutex::new(0xAAAA_0001_u32));
        let probe_serial = Arc::clone(&serial);
        let probe_mount = mount.clone();

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 * gib,
                free_bytes: 32 * gib,
            }],
            None,
        );
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 * gib,
                        free_bytes: 40 * gib,
                    },
                    volume_id: Some(*probe_serial.lock().unwrap()),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_initial_scan();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "initial scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        let old_gen = session.generation();

        // Swap media and start F5 reload (keeping old map onscreen until scan lands).
        thread::sleep(Duration::from_millis(2));
        *serial.lock().unwrap() = 0xBBBB_0002;
        session.reload();
        assert!(session.is_scanning());

        // A drive probe seeing the new serial clears the stale old map and bumps
        // generation WITHOUT cancelling the in-flight reload scan.
        let now = Instant::now();
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: now,
            finished_at: now,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 * gib,
                    free_bytes: 40 * gib,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert!(session.scanned().is_none());
        assert_ne!(session.generation(), old_gen);
        assert!(session.is_scanning(), "reload scan must stay running");

        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "reload scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(session.scanned().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_zoom_in_locks_to_selected_folder_and_stops_when_reached() {
        let dir = temp_dir("wheel-selected-folder");
        fs::create_dir_all(dir.join("outer").join("inner").join("leaf")).unwrap();
        fs::write(
            dir.join("outer").join("inner").join("leaf").join("a.bin"),
            vec![0u8; 200],
        )
        .unwrap();
        fs::create_dir_all(dir.join("other")).unwrap();
        fs::write(dir.join("other").join("b.bin"), vec![0u8; 100]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);

        // Children sort by size: outer [0] (200 B) -> inner [0, 0] -> leaf [0, 0, 0];
        // other [1] (100 B). Select outer/inner.
        session.select(Some(vec![0, 0]));
        assert_eq!(
            session.wheel_zoom_target(),
            WheelZoomTarget::SelectedStep(vec![0])
        );
        // Hovering unrelated `other` [1] still names the selected target for scroll up,
        // and hovering a file in the current folder (`open = &[]`) still shows the scroll hint.
        let hint = session.zoom_hint(&[1]).unwrap();
        assert!(
            hint.contains("scroll up to open selected outer ("),
            "{hint}"
        );
        let file_hint = session.zoom_hint(&[]).unwrap();
        assert!(
            file_hint.starts_with("Scroll up to open selected outer ("),
            "{file_hint}"
        );

        // Even with pointer over unrelated `other` [1], wheel-up zooms strictly into `outer`.
        assert!(session.zoom_wheel_in(Some(&[1])));
        assert_eq!(session.zoom(), &[0]);
        assert_eq!(session.selected(), Some(&[0, 0][..]));

        // Second notch reaches `outer/inner` even with no pointer target.
        assert!(session.zoom_wheel_in(None));
        assert_eq!(session.zoom(), &[0, 0]);
        assert_eq!(
            session.wheel_zoom_target(),
            WheelZoomTarget::SelectedReached
        );

        // Further notches stop at the selected folder instead of drilling into `leaf`,
        // and the status hint puts the unlock action first so it survives truncation,
        // even if a mid-gesture rescan stopped the gesture.
        assert!(!session.zoom_wheel_in(Some(&[0, 0, 0])));
        assert_eq!(session.zoom(), &[0, 0]);
        let reached_hint = session.zoom_hint(&[0]).unwrap();
        assert!(!reached_hint.contains("scroll up"), "{reached_hint}");
        assert!(
            reached_hint.starts_with("Esc to unlock wheel zoom;"),
            "{reached_hint}"
        );
        let reached_stopped = session
            .zoom_hint_with_anchor(&[0], WheelHintAnchor::Stopped)
            .unwrap();
        assert_eq!(reached_stopped, reached_hint);
        let reached_empty = session.zoom_hint(&[]).unwrap();
        assert!(
            reached_empty.contains("current folder selected"),
            "{reached_empty}"
        );
        // While a rescan is running, Shift+Esc is advertised so users can unlock
        // wheel zoom even on a fully tiled map without stopping the scan.
        session.reload();
        let scanning_hint = session.zoom_hint(&[0]).unwrap();
        assert!(
            scanning_hint.starts_with("Shift+Esc to unlock wheel zoom;"),
            "{scanning_hint}"
        );
        session.stop_scan();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_zoom_in_locks_to_selected_files_parent_folder_and_stops() {
        let dir = temp_dir("wheel-selected-file");
        fs::create_dir_all(dir.join("outer").join("inner").join("sub")).unwrap();
        fs::write(
            dir.join("outer").join("inner").join("big.bin"),
            vec![0u8; 300],
        )
        .unwrap();
        fs::write(
            dir.join("outer").join("inner").join("sub").join("s.bin"),
            vec![0u8; 100],
        )
        .unwrap();
        fs::write(dir.join("root.bin"), vec![0u8; 50]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);

        // Select nested file outer/inner/big.bin ([0, 0, 0]): zooms to outer -> outer/inner, then stops.
        session.select(Some(vec![0, 0, 0]));
        assert!(session.zoom_wheel_in(Some(&[0, 0, 1])));
        assert_eq!(session.zoom(), &[0]);
        assert!(session.zoom_wheel_in(Some(&[0, 0, 1])));
        assert_eq!(session.zoom(), &[0, 0]);
        assert_eq!(
            session.wheel_zoom_target(),
            WheelZoomTarget::SelectedReached
        );
        // Must not jump into sibling subfolder `sub` ([0, 0, 1]).
        assert!(!session.zoom_wheel_in(Some(&[0, 0, 1])));
        assert_eq!(session.zoom(), &[0, 0]);

        // Select root.bin ([1]) directly at scan root: already in its parent folder, so stop,
        // and the status hint explains the lock even if the file is hidden in a group tile.
        session.zoom_to(Vec::new());
        session.select(Some(vec![1]));
        assert_eq!(
            session.wheel_zoom_target(),
            WheelZoomTarget::SelectedReached
        );
        // A no-op Home / zoom_to([]) while already at root must keep the explicit selection locked.
        session.zoom_to(Vec::new());
        assert_eq!(
            session.wheel_zoom_target(),
            WheelZoomTarget::SelectedReached
        );
        assert!(!session.zoom_wheel_in(Some(&[0])));
        assert!(session.zoom().is_empty());
        let file_locked_hint = session.zoom_hint(&[0]).unwrap();
        assert!(
            file_locked_hint.starts_with("Esc to unlock wheel zoom;"),
            "{file_locked_hint}"
        );
        assert!(
            !file_locked_hint.contains("scroll up"),
            "{file_locked_hint}"
        );
        let file_locked_empty = session.zoom_hint(&[]).unwrap();
        assert!(
            file_locked_empty.contains("selected file in current folder"),
            "{file_locked_empty}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_zoom_in_falls_back_to_pointer_when_unselected_or_off_view() {
        let dir = temp_dir("wheel-unselected");
        fs::create_dir_all(dir.join("a").join("b")).unwrap();
        fs::write(dir.join("a").join("b").join("f.bin"), vec![0u8; 200]).unwrap();
        fs::create_dir_all(dir.join("c").join("d")).unwrap();
        fs::write(dir.join("c").join("d").join("g.bin"), vec![0u8; 100]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);

        // Unselected: steps one level at a time toward the anchored pointer folder,
        // stopping once reached.
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);
        assert!(session.zoom_wheel_in(Some(&[0, 0])));
        assert_eq!(session.zoom(), &[0]);
        assert!(session.zoom_wheel_in(Some(&[0, 0])));
        assert_eq!(session.zoom(), &[0, 0]);
        assert!(!session.zoom_wheel_in(Some(&[0, 0])));
        assert_eq!(session.zoom(), &[0, 0]);

        // Off-view selection (`[0]` while zoomed into `[1]`): treats current view as unselected.
        session.select(Some(vec![0]));
        session.zoom_to(vec![1]);
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);
        assert!(session.zoom_wheel_in(Some(&[1, 0])));
        assert_eq!(session.zoom(), &[1, 0]);

        // Zooming out marks the left folder as a landmark without locking wheel-up back into it.
        session.zoom_to(Vec::new());
        session.select(None);
        assert!(session.zoom_wheel_in(Some(&[0])));
        assert_eq!(session.zoom(), &[0]);
        session.zoom_out();
        assert!(session.zoom().is_empty());
        assert_eq!(session.selected(), Some(&[0][..]));
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);
        // Hovering sibling folder `c` ([1]) and scrolling up opens `c`, not `a`.
        assert!(session.zoom_wheel_in(Some(&[1])));
        assert_eq!(session.zoom(), &[1]);

        // Double-clicking a folder (select then zoom_to that same folder) does not leave
        // wheel-up locked to the already-open folder.
        session.zoom_to(Vec::new());
        session.select(Some(vec![0]));
        session.zoom_to(vec![0]);
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);
        assert!(session.zoom_wheel_in(Some(&[0, 0])));
        assert_eq!(session.zoom(), &[0, 0]);

        // Double-clicking a file (select file `[0, 0, 0]` then zoom_to its folder `[0, 0]`)
        // unlocks wheel-up too once that folder opens.
        session.zoom_to(Vec::new());
        session.select(Some(vec![0, 0, 0]));
        session.zoom_to(vec![0, 0]);
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);

        // Pressing Enter / Zoom In (`zoom_in`) into a selected folder also unlocks once open.
        session.zoom_to(Vec::new());
        session.select(Some(vec![0]));
        session.zoom_in();
        assert_eq!(session.zoom(), &[0]);
        assert_eq!(session.wheel_zoom_target(), WheelZoomTarget::Unselected);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zoom_hint_with_anchor_matches_selection_free_space_and_stopped_gestures() {
        let dir = temp_dir("wheel-hint-anchor");
        fs::create_dir_all(dir.join("a").join("b")).unwrap();
        fs::write(dir.join("a").join("b").join("f.bin"), vec![0u8; 200]).unwrap();
        fs::create_dir_all(dir.join("c")).unwrap();
        fs::write(dir.join("c").join("g.bin"), vec![0u8; 100]).unwrap();
        let mut session = Session::new(Some(dir.clone()), Vec::new(), None);
        finish_scan(&mut session);

        // Unselected over free space or current-folder file (`open = []`): no hint without anchor.
        assert_eq!(
            session.zoom_hint_with_anchor(&[], WheelHintAnchor::None),
            None
        );
        // Active unselected anchor deeper than current zoom shows scroll hint even over free space.
        let free_anchor = session
            .zoom_hint_with_anchor(&[], WheelHintAnchor::Folder(&[0, 0]))
            .unwrap();
        assert!(free_anchor.starts_with("Scroll up to open a ("));
        // Stopped gesture (after mid-gesture rescan) suppresses scroll hint even over folders.
        let stopped = session
            .zoom_hint_with_anchor(&[1], WheelHintAnchor::Stopped)
            .unwrap();
        assert!(stopped.starts_with("Double-click to open c ("));
        assert!(!stopped.contains("scroll up"));
        assert_eq!(
            session.zoom_hint_with_anchor(&[], WheelHintAnchor::Stopped),
            None
        );

        // Selected subfolder shows scroll hint even over free space (`open = []`),
        // unless the in-flight gesture was stopped by a rescan.
        session.select(Some(vec![0, 0]));
        let selected_free = session
            .zoom_hint_with_anchor(&[], WheelHintAnchor::None)
            .unwrap();
        assert!(selected_free.starts_with("Scroll up to open selected a ("));
        assert_eq!(
            session.zoom_hint_with_anchor(&[], WheelHintAnchor::Stopped),
            None
        );
        let selected_stopped = session
            .zoom_hint_with_anchor(&[1], WheelHintAnchor::Stopped)
            .unwrap();
        assert!(selected_stopped.starts_with("Double-click to open c ("));
        assert!(!selected_stopped.contains("scroll up"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn panicking_mount_probe_recovers_worker_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let mut session = Session::new(
            None,
            vec![DriveInfo {
                mount: String::from("P:\\"),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        session.set_mount_probe(move |mount| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            assert!(n > 0, "simulated probe panic on first call");
            MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 64 << 30,
                    free_bytes: 48 << 30,
                },
                volume_id: Some(0x1234),
            }
        });
        assert!(session.enqueue_mount_space(MountRequest {
            mount: String::from("P:\\"),
            exact: true,
            allow_insert: false,
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "panicking probe left worker busy"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A second probe on the same mount must still run and update free space.
        assert!(session.enqueue_mount_space(MountRequest {
            mount: String::from("P:\\"),
            exact: true,
            allow_insert: false,
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.busy() {
            session.poll();
            assert!(Instant::now() < deadline, "follow-up probe did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[0].free_bytes, 48 << 30);
    }

    #[test]
    fn removed_discovered_mount_not_yet_in_picker_invalidates_scan() {
        use std::sync::Mutex;
        let dir = temp_dir("removed-before-picker-insert");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let present = Arc::new(Mutex::new(true));
        let discover_present = Arc::clone(&present);
        let discover_mount = mount.clone();
        let id_mount = mount.clone();

        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        session.set_volume_identity(move |_| Some((id_mount.clone(), 0xAAAA_0001)));
        session.set_mount_discover(move |_| {
            if *discover_present.lock().unwrap() {
                vec![discover_mount.clone()]
            } else {
                Vec::new()
            }
        });
        // Capacity probe fails so the mount stays absent from `self.drives`.
        session.set_mount_probe(|_| MountProbeResult::Failed);
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        let old_gen = session.generation();

        // First discovery sees the mount (records it in `discovered_mounts`)
        // while the failing probe keeps `self.drives` empty.
        let _ = session.refresh_drives_and_wait(Duration::from_millis(50));
        assert!(session.drives().is_empty());
        assert!(session.scanned().is_some());

        // Now unplug the mount: rediscovery drops it and must invalidate the
        // displayed map and report changed = true.
        *present.lock().unwrap() = false;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(50)));
        assert!(session.scanned().is_none());
        assert!(session.target().is_none());
        assert_ne!(session.generation(), old_gen);
        assert_eq!(session.status(), "No drives found.");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_less_scan_invalidated_on_confirmed_post_scan_serial_change() {
        let dir = temp_dir("identity-less-serial-change");
        fs::write(dir.join("keep.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        // Transient identity failure during scan: scanned_volume is None.
        session.set_volume_identity(|_| None);
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        assert!(session.scanned_volume.is_none());
        let old_gen = session.generation();

        // First post-scan probe establishes serial A: map stays valid, delete
        // stays fail-closed because scanned_volume is still None.
        let t1 = Instant::now() + Duration::from_millis(1);
        let _ = session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t1,
            finished_at: t1,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        });
        assert!(session.scanned().is_some());
        session.select(Some(vec![0]));
        session.settings.confirm_before_delete = false;
        assert_eq!(session.delete_request(), DeleteRequest::Refused);

        // Second post-scan probe observes serial B: must invalidate the map.
        let t2 = t1 + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t2,
            finished_at: t2,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert!(session.scanned().is_none());
        assert_ne!(session.generation(), old_gen);
        assert!(session.status().contains("was replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_only_probe_without_picker_entry_still_invalidates_replaced_scan() {
        let dir = temp_dir("target-probe-no-picker-row");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let id_mount = mount.clone();
        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        session.set_volume_identity(move |_| Some((id_mount.clone(), 0xAAAA_0001)));
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.drives().is_empty());
        assert!(session.scanned().is_some());
        let old_gen = session.generation();

        // Target-only probe (`allow_insert: false`) sees a newer differing serial
        // while the mount is still absent from `self.drives`: must invalidate
        // without inserting into the picker.
        let t = Instant::now() + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t,
            finished_at: t,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 30 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert!(session.drives().is_empty());
        assert!(session.scanned().is_none());
        assert_ne!(session.generation(), old_gen);
        assert_eq!(session.status(), "No drives found.");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_unavailable_discovery_probe_retries_for_missing_drive() {
        let dir = temp_dir("stale-unavail-discovery-retry");
        fs::write(dir.join("doc.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let probe_mount = mount.clone();
        let id_mount = mount.clone();
        let stale_t = Instant::now();
        thread::sleep(Duration::from_millis(2));

        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        session.set_volume_identity(move |_| Some((id_mount.clone(), 0xAAAA_0001)));
        session.set_mount_probe(move |candidate| {
            if candidate == probe_mount {
                MountProbeResult::Available {
                    drive: DriveInfo {
                        mount: candidate.to_owned(),
                        total_bytes: 64 << 30,
                        free_bytes: 32 << 30,
                    },
                    volume_id: Some(0xAAAA_0001),
                }
            } else {
                MountProbeResult::Unavailable
            }
        });
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.drives().is_empty());

        // Deliver a stale `Unavailable` discovery probe sampled before the scan
        // identified the volume: must re-enqueue an insertion-capable probe.
        assert!(!session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: stale_t,
            finished_at: stale_t,
            exact: true,
            allow_insert: true,
            outcome: MountProbeResult::Unavailable,
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.drives().is_empty() {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "stale unavailable retry did not insert mount"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.drives()[0].mount, mount);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_drives_and_wait_waits_for_insertion_capable_discovery_probe() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (first_started_tx, first_started_rx) = mpsc::channel::<()>();
        let (release_first_tx, release_first_rx) = mpsc::channel::<()>();
        let release_first_rx = Mutex::new(release_first_rx);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);

        let mut session = Session::new(None, Vec::new(), None);
        session.set_mount_discover(|_| vec![String::from("M:\\")]);
        session.set_mount_probe(move |mount| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let _ = first_started_tx.send(());
                let _ = release_first_rx.lock().unwrap().recv();
            }
            MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0x5555_0001),
            }
        });

        // Queue a target-only (`allow_insert: false`) probe on M:\ first.
        assert!(session.enqueue_mount_space(MountRequest {
            mount: String::from("M:\\"),
            exact: false,
            allow_insert: false,
        }));
        first_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("target-only probe did not start");
        // Release it right after `refresh_drives_and_wait` starts so both
        // results arrive during the wait window.
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            let _ = release_first_tx.send(());
        });

        assert!(session.refresh_drives_and_wait(Duration::from_secs(2)));
        assert_eq!(
            session.drives().len(),
            1,
            "wait must not return after the non-inserting probe before discovery inserts M:\\"
        );
        assert_eq!(session.drives()[0].mount, "M:\\");
    }

    #[test]
    fn removed_identity_less_discovered_mount_invalidates_scan() {
        use std::sync::Mutex;
        let dir = temp_dir("removed-identity-less-discovered");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let present = Arc::new(Mutex::new(true));
        let discover_present = Arc::clone(&present);
        let discover_mount = mount.clone();

        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        // Both volume identification and capacity probe fail, so neither
        // `scanned_volume` nor `self.drives` contains the mount.
        session.set_volume_identity(|_| None);
        session.set_mount_discover(move |_| {
            if *discover_present.lock().unwrap() {
                vec![discover_mount.clone()]
            } else {
                Vec::new()
            }
        });
        session.set_mount_probe(|_| MountProbeResult::Failed);
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        assert!(session.scanned_volume.is_none());
        let old_gen = session.generation();

        // First discovery records the mount in `discovered_mounts` while
        // `self.drives` remains empty.
        let _ = session.refresh_drives_and_wait(Duration::from_millis(50));
        assert!(session.drives().is_empty());
        assert!(session.scanned().is_some());

        // Removing the mount from discovery must invalidate the identity-less
        // scan and report changed = true.
        *present.lock().unwrap() = false;
        assert!(session.refresh_drives_and_wait(Duration::from_millis(50)));
        assert!(session.scanned().is_none());
        assert!(session.target().is_none());
        assert_ne!(session.generation(), old_gen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mid_scan_serial_transition_rejects_identity_less_scan() {
        use std::sync::Mutex;
        let dir = temp_dir("mid-scan-serial-transition");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        // Identity callback fails (identity-less scan) and pauses the scan
        // worker so two successive probes observe serial A then serial B while
        // the scan is still in flight.
        session.set_volume_identity(move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
            None
        });
        session.start_initial_scan();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("scan worker did not enter identity callback");

        let t1 = Instant::now() + Duration::from_millis(1);
        let _ = session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t1,
            finished_at: t1,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        });
        let t2 = t1 + Duration::from_millis(1);
        let _ = session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t2,
            finished_at: t2,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        });
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.is_scanning() {
            session.poll();
            assert!(Instant::now() < deadline, "scan did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            session.scanned().is_none(),
            "identity-less scan spanning a serial transition must be rejected"
        );
        assert!(session.status().contains("was replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_starts_with_components_ignore_case_is_component_aware() {
        assert!(path_starts_with_components_ignore_case(
            Path::new("/data/photos/img.jpg"),
            Path::new("/Data/")
        ));
        assert!(path_starts_with_components_ignore_case(
            Path::new("/DATA"),
            Path::new("/data/")
        ));
        assert!(!path_starts_with_components_ignore_case(
            Path::new("/Data2/photos"),
            Path::new("/Data/")
        ));
        assert!(!path_starts_with_components_ignore_case(
            Path::new("/data"),
            Path::new("/data/sub")
        ));
        // Unicode single-scalar uppercase equivalence (NTFS $UpCase):
        // both Greek final sigma and medial sigma match capital sigma, while
        // eszett does not expand to "SS".
        assert!(path_starts_with_components_ignore_case(
            Path::new("/ς/photos"),
            Path::new("/Σ/")
        ));
        assert!(path_starts_with_components_ignore_case(
            Path::new("/σ/photos"),
            Path::new("/Σ/")
        ));
        assert!(!path_starts_with_components_ignore_case(
            Path::new("/SS/photos"),
            Path::new("/ß/")
        ));
        // Supplementary-plane characters (UTF-16 surrogate pairs) are NOT folded
        // by NTFS `$UpCase`: Deseret small letter long I (U+10428) != capital (U+10400).
        assert!(!path_starts_with_components_ignore_case(
            Path::new("/\u{10428}/photos"),
            Path::new("/\u{10400}/")
        ));
        // Unicode mount equivalence across resolved volume identity and discovery.
        assert!(mounts_equal("C:\\École\\", "C:\\école\\"));
        assert!(!mounts_equal("C:\\\u{10428}\\", "C:\\\u{10400}\\"));
        // Component depth ranks nested mounts deeper than parent mounts even
        // when the parent's Unicode spelling has more UTF-8 bytes (`ſ` = 2 B vs `S` = 1 B).
        assert!(path_starts_with_components_ignore_case(
            Path::new("/SSSS/X/file"),
            Path::new("/\u{017f}\u{017f}\u{017f}\u{017f}/")
        ));
        assert!(path_starts_with_components_ignore_case(
            Path::new("/SSSS/X/file"),
            Path::new("/SSSS/X/")
        ));
        assert!(mount_depth("/SSSS/X/") > mount_depth("/\u{017f}\u{017f}\u{017f}\u{017f}/"));
    }

    #[test]
    fn unicode_resolved_volume_mount_invalidates_on_differing_case_probe() {
        let dir = temp_dir("unicode-mount-serial-invalidation");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount_lower = format!("{}/école", dir.display());
        let mount_upper = format!("{}/École", dir.display());
        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount_lower.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        // Identity hook reports `.../École` while discovery/picker uses `.../école`.
        session.set_volume_identity(move |_| Some((mount_upper.clone(), 0xAAAA_0001)));
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        let old_gen = session.generation();

        let t = Instant::now() + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount_lower.clone(),
            started_at: t,
            finished_at: t,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount_lower,
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert!(
            session.scanned().is_none(),
            "Unicode case-equivalent mount probe must invalidate replaced scan"
        );
        assert_ne!(session.generation(), old_gen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn differently_cased_discovery_and_probes_share_one_picker_and_serial_slot() {
        let dir = temp_dir("unicode-mount-dedup-and-key");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount_lower = format!("{}/école", dir.display());
        let mount_upper = format!("{}/École", dir.display());
        let discover_lower = mount_lower.clone();
        let discover_upper = mount_upper.clone();
        let id_upper = mount_upper.clone();

        let mut session = Session::new_paused(Some(dir.clone()), Vec::new(), None);
        // Scan resolves `.../École` (before picker insertion).
        session.set_volume_identity(move |_| Some((id_upper.clone(), 0xAAAA_0001)));
        // Discovery reports `.../école` (and duplicate `.../École` to test dedup).
        session.set_mount_discover(move |_| vec![discover_lower.clone(), discover_upper.clone()]);
        session.set_mount_probe(|_| MountProbeResult::Failed);
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        assert_eq!(session.drive_volume_id.len(), 1);

        // Run discovery (records `.../école` in `discovered_mounts`, deduplicated).
        let _ = session.refresh_drives_and_wait(Duration::from_millis(50));
        assert_eq!(session.discovered_mounts.as_ref().unwrap().len(), 1);
        assert!(session.drives().is_empty());

        // Target-only probe using the resolved spelling `.../École` must NOT be
        // rejected by `discovered_mounts`, and must still reconcile serials.
        let t1 = Instant::now() + Duration::from_millis(1);
        assert!(!session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount_upper.clone(),
            started_at: t1,
            finished_at: t1,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount_upper.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        }));
        assert_eq!(session.drive_volume_id.len(), 1);

        // Discovery inserts `.../école`; a subsequent insert probe for `.../École`
        // must update in place without creating duplicate picker or serial entries.
        let t2 = t1 + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount_lower.clone(),
            started_at: t2,
            finished_at: t2,
            exact: true,
            allow_insert: true,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount_lower,
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        }));
        let t3 = t2 + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount_upper.clone(),
            started_at: t3,
            finished_at: t3,
            exact: true,
            allow_insert: true,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount_upper,
                    total_bytes: 64 << 30,
                    free_bytes: 40 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        assert_eq!(session.drives().len(), 1);
        assert_eq!(session.drive_volume_id.len(), 1);
        assert!(session.scanned().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_less_displayed_map_invalidated_during_cancelled_reload() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = temp_dir("identity-less-reload-cancel");
        fs::write(dir.join("file.txt"), vec![0_u8; 512]).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let calls = Arc::new(AtomicUsize::new(0));
        let (reload_entered_tx, reload_entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);

        let mut session = Session::new_paused(
            Some(dir.clone()),
            vec![DriveInfo {
                mount: mount.clone(),
                total_bytes: 64 << 30,
                free_bytes: 32 << 30,
            }],
            None,
        );
        session.set_volume_identity(move |_| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            if call >= 1 {
                let _ = reload_entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            None
        });
        session.start_initial_scan();
        finish_scan(&mut session);
        assert!(session.scanned().is_some());
        assert!(session.scanned_volume.is_none());
        let old_gen = session.generation();

        // Establish post-scan serial A on the identity-less map.
        let t1 = Instant::now() + Duration::from_millis(1);
        let _ = session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t1,
            finished_at: t1,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xAAAA_0001),
            },
        });
        assert!(session.scanned().is_some());

        // Start a same-root reload (old map stays onscreen), then observe
        // serial B while the reload is still running.
        session.reload();
        reload_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reload did not start");
        let t2 = t1 + Duration::from_millis(1);
        assert!(session.apply_mount_result(MountResult {
            worker_id: 1,
            mount: mount.clone(),
            started_at: t2,
            finished_at: t2,
            exact: true,
            allow_insert: false,
            outcome: MountProbeResult::Available {
                drive: DriveInfo {
                    mount: mount.clone(),
                    total_bytes: 64 << 30,
                    free_bytes: 32 << 30,
                },
                volume_id: Some(0xBBBB_0002),
            },
        }));
        // The stale map is invalidated immediately without cancelling the reload.
        assert!(session.scanned().is_none());
        assert!(session.is_scanning());
        assert_ne!(session.generation(), old_gen);

        // Even if the reload is cancelled, the replaced old map stays gone.
        session.stop_scan();
        let _ = release_tx.send(());
        assert!(session.scanned().is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
