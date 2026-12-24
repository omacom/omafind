//! The coordinator: owns the file list, the worker child and the power/pause state; everything else sends it
//! messages.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use omafind_client::{Event, Root, Status};
use omafind_core::config::Config;
use omafind_index::crawler::{change_filter, crawl, crawl_folder, in_code_project};
use omafind_store::Store;

use crate::power::PowerState;
use crate::searcher::Searcher;
use crate::worker::Line;

pub enum Msg {
    Changed(Vec<PathBuf>),
    Crawl,
    Pause,
    Resume,
    SetRoots {
        folders: Vec<PathBuf>,
        code: Vec<PathBuf>,
    },
    Power(PowerState),
    SetPower(omafind_core::config::PowerConfig),
    Worker(Line),
    WorkerExited,
    Shutdown,
    /// The package was upgraded: stop cleanly and run the new binary, at this path (read at start: once replaced,
    /// `current_exe` names the deleted file).
    Restart(PathBuf),
}

/// What every thread may read: the state the status reports, and where to send events.
#[derive(Default)]
pub struct Shared {
    pub state: Mutex<State>,
    pub subscribers: Mutex<Vec<Sender<Event>>>,
}

#[derive(Default, Clone)]
pub struct State {
    pub paused: bool,
    /// Setting up the folder watches (one inotify watch per directory): seconds on a big tree.
    pub starting: bool,
    pub power: PowerState,
    pub worker_running: bool,
    pub crawling: bool,
    pub current: Option<String>,
    pub roots: Vec<Root>,
    pub config: Config,
    /// Why indexing can't run (the model files are missing, the worker dies while starting), for the status to say
    /// instead of "indexing" forever. Cleared when a worker starts and gets ready.
    pub problem: Option<String>,
}

impl State {
    fn crawl_paths(&self) -> (Vec<omafind_index::Root>, Vec<PathBuf>) {
        let mut roots: Vec<_> = self
            .roots
            .iter()
            .map(|r| omafind_index::Root {
                path: r.path.clone(),
                code: r.code,
            })
            .collect();
        // The watcher searches backwards for the most specific root in each index.
        roots.sort_by_key(|r| r.path.components().count());
        (roots, self.config.excludes())
    }

    fn power_ok(&self) -> bool {
        !(self.config.power.pause_in_power_saver && self.power.power_saver)
            && !(self.config.power.wait_for_ac && self.power.on_battery)
    }

    pub fn state_name(&self) -> &'static str {
        if self.paused {
            "paused"
        } else if self.config.power.wait_for_ac && self.power.on_battery {
            "waiting_for_ac"
        } else if self.config.power.pause_in_power_saver && self.power.power_saver {
            "paused_power_saver"
        } else if self.problem.is_some() {
            "stuck"
        } else if self.starting {
            "starting"
        } else if self.crawling {
            "crawling"
        } else if self.worker_running {
            "indexing"
        } else {
            "idle"
        }
    }
}

/// The code index lives beside the main one: `index.sqlite` → `code.sqlite`.
pub fn code_index_path(index_path: &std::path::Path) -> PathBuf {
    index_path.with_file_name("code.sqlite")
}

/// The status, from the shared state and a store connection (code index counts included).
pub fn status(
    shared: &Shared,
    store: &Store,
    code_store: &Store,
    searcher: &Searcher,
) -> Result<Status> {
    let state = shared.state.lock().unwrap().clone();
    let stats = store.stats()?;
    let code = code_store.stats()?;
    let mut kinds: Vec<(omafind_core::FileKind, i64, i64)> = Vec::new();
    for (kind, done, total) in stats.progress.iter().chain(&code.progress) {
        let Some(kind) = omafind_core::FileKind::parse(kind) else {
            continue;
        };
        match kinds.iter_mut().find(|(k, _, _)| *k == kind) {
            Some(entry) => {
                entry.1 += done;
                entry.2 += total;
            }
            None => kinds.push((kind, *done, *total)),
        }
    }
    kinds.sort_by_key(|(k, _, _)| k.priority());
    let pending = stats.pending + code.pending;
    let done = stats.indexed + stats.failed + code.indexed + code.failed;
    let eta_seconds = {
        static RUN: Mutex<Option<(Instant, i64)>> = Mutex::new(None);
        let mut run = RUN.lock().unwrap();
        if pending == 0 {
            *run = None;
            None
        } else {
            let (since, at) = *run.get_or_insert((Instant::now(), done));
            let elapsed = since.elapsed().as_secs_f64();
            let rate = (done - at) as f64 / elapsed.max(1e-3);
            (elapsed > 20.0 && rate > 0.0).then(|| pending as f64 / rate)
        }
    };
    let (vectors_in_memory, vectors_bytes) = searcher.vectors_loaded();
    Ok(Status {
        version: env!("CARGO_PKG_VERSION").into(),
        roots: state.roots.clone(),
        files: stats.files + code.files,
        indexed: stats.indexed + code.indexed,
        pending: stats.pending + code.pending,
        failed: stats.failed + code.failed,
        chunks: stats.chunks + code.chunks,
        state: state.state_name().into(),
        problem: state.problem.clone(),
        current: state.current.clone(),
        paused: state.paused,
        on_battery: state.power.on_battery,
        power_saver: state.power.power_saver,
        query_encoder_loaded: searcher.is_loaded(),
        worker_running: state.worker_running,
        llama_version: store.get_meta("llama_version")?.unwrap_or_default(),
        vector_version: store.vector_version()?,
        kinds,
        eta_seconds,
        vectors_in_memory,
        vectors_bytes,
    })
}

pub fn broadcast(shared: &Shared, event: Event) {
    let mut subscribers = shared.subscribers.lock().unwrap();
    subscribers.retain(|s| s.send(event.clone()).is_ok());
}

struct Worker {
    child: Child,
    stdin: std::process::ChildStdin,
    /// It loaded the model: an exit before that is a failure to start, not the end of a queue.
    ready: bool,
}

struct Coordinator {
    shared: Arc<Shared>,
    searcher: Arc<Searcher>,
    store: Store,
    code_store: Store,
    worker: Option<Worker>,
    tx: Sender<Msg>,
    watcher: Option<notify::RecommendedWatcher>,
    last_status: Instant,
}

// Deleting and reinserting a nested root's files would discard their chunks and vectors.
fn remove_missing(
    store: &Store,
    folder: &Path,
    keep: &HashSet<PathBuf>,
    roots: &[omafind_index::Root],
    code: bool,
) -> Result<usize> {
    store.remove_unless(folder, |path| {
        keep.contains(path)
            || roots.iter().any(|r| {
                r.code == code
                    && r.path != folder
                    && r.path.starts_with(folder)
                    && path.starts_with(&r.path)
            })
    })
}

pub fn main() -> Result<()> {
    let config = Config::load()?;
    let index_path = std::env::var_os("OMAFIND_INDEX")
        .map(PathBuf::from)
        .unwrap_or_else(omafind_core::paths::index_path);
    let code_index_path = code_index_path(&index_path);
    let store = Store::open(&index_path)?;
    let code_store = Store::open(&code_index_path)?;
    for s in [&store, &code_store] {
        if s.vector_version()? != omafind_core::model::VECTOR_VERSION {
            crate::log!(
                "vectors {} → {}: embedding everything again",
                s.vector_version()?,
                omafind_core::model::VECTOR_VERSION
            );
            s.reset_all()?;
            s.set_meta(
                "vector_version",
                &omafind_core::model::VECTOR_VERSION.to_string(),
            )?;
        }
    }
    let shared = Arc::new(Shared::default());
    let cpu = config.search.device == "cpu";
    let searcher = Searcher::new(
        index_path.clone(),
        code_index_path,
        cpu,
        config.search.unload_after_minutes,
    )?;
    let (tx, rx) = channel::<Msg>();

    // Roots: the config's, else what the store remembers from `omafind index`.
    let mut roots: Vec<Root> = config
        .folders()
        .into_iter()
        .map(|path| Root { path, code: false })
        .collect();
    roots.extend(
        config
            .code_roots()
            .into_iter()
            .map(|path| Root { path, code: true }),
    );
    if roots.is_empty() {
        roots = store
            .roots()?
            .into_iter()
            .map(|(path, code)| Root { path, code })
            .collect();
    }
    {
        let mut state = shared.state.lock().unwrap();
        state.paused = store.get_meta("paused")?.as_deref() == Some("1");
        state.starting = true;
        state.roots = roots.clone();
        state.config = config.clone();
    }

    // Threads: the socket server, the power watcher, signals.
    crate::server::start(shared.clone(), searcher.clone(), tx.clone())?;
    {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("omafind-power".into())
            .spawn(move || crate::power::watch(tx))?;
    }
    {
        let tx = tx.clone();
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGHUP,
        ])?;
        std::thread::Builder::new()
            .name("omafind-signals".into())
            .spawn(move || {
                for _ in signals.forever() {
                    let _ = tx.send(Msg::Shutdown);
                }
            })?;
    }

    let mut coordinator = Coordinator {
        shared,
        searcher,
        store,
        code_store,
        worker: None,
        tx: tx.clone(),
        watcher: None,
        last_status: Instant::now(),
    };
    coordinator.watch_roots();
    // The first crawl is queued below: report it as begun, so nobody sees an idle daemon in between.
    coordinator.shared.state.lock().unwrap().crawling = true;
    crate::log!(
        "omafindd {} up: {} roots, index {}",
        env!("CARGO_PKG_VERSION"),
        roots.len(),
        omafind_core::paths::tilde(&index_path)
    );
    let _ = tx.send(Msg::Crawl);
    // Leaked: the watcher must live as long as the process.
    match std::env::current_exe()
        .map_err(anyhow::Error::from)
        .and_then(|exe| {
            let tx = tx.clone();
            let path = exe.clone();
            crate::upgrade::watch(exe, move || {
                let _ = tx.send(Msg::Restart(path.clone()));
            })
        }) {
        Ok(watcher) => std::mem::forget(watcher),
        Err(error) => crate::log!("not watching for upgrades: {error:#}"),
    }
    coordinator.run(rx)
}

impl Coordinator {
    fn run(&mut self, rx: Receiver<Msg>) -> Result<()> {
        for msg in rx {
            match msg {
                Msg::Changed(paths) => self.changed(paths)?,
                Msg::Crawl => self.crawl_all()?,
                Msg::Pause => {
                    self.set_paused(true)?;
                }
                Msg::Resume => {
                    self.set_paused(false)?;
                }
                Msg::SetRoots { folders, code } => self.set_roots(folders, code)?,
                Msg::Power(power) => {
                    let changed = {
                        let mut state = self.shared.state.lock().unwrap();
                        let changed = state.power != power;
                        state.power = power;
                        changed
                    };
                    if changed {
                        crate::log!(
                            "power: battery {} power-saver {}",
                            power.on_battery,
                            power.power_saver
                        );
                        self.apply_gate();
                        self.send_status()?;
                    }
                }
                Msg::SetPower(power) => {
                    {
                        let mut state = self.shared.state.lock().unwrap();
                        state.config.power = power;
                        if let Err(error) = state.config.save() {
                            crate::log!("can't save config: {error:#}");
                        }
                    }
                    self.apply_gate();
                    self.send_status()?;
                }
                Msg::Worker(line) => self.worker_line(line)?,
                Msg::WorkerExited => {
                    let mut started = true;
                    if let Some(mut worker) = self.worker.take() {
                        let _ = worker.child.wait();
                        started = worker.ready;
                    }
                    {
                        let mut state = self.shared.state.lock().unwrap();
                        state.worker_running = false;
                        state.current = None;
                        if !started {
                            // Starting it again straight away would fail the same way, in a loop. The next file
                            // change, `resume` or setup tries again.
                            state.problem = Some(
                                "The indexer stopped while loading the model: `journalctl --user -u omafindd` says why"
                                    .into(),
                            );
                        }
                    }
                    if started {
                        // Files that landed while it was finishing.
                        self.maybe_start_worker()?;
                    } else {
                        crate::log!(
                            "worker exited before it was ready; not restarting it until something changes"
                        );
                    }
                    self.send_status()?;
                }
                Msg::Shutdown => {
                    crate::log!("shutting down");
                    self.stop();
                    return Ok(());
                }
                Msg::Restart(exe) => {
                    crate::log!("upgraded: restarting into the new binary");
                    self.stop();
                    // Same process, new code: systemd keeps tracking it, and the window reconnects to the socket.
                    let error = std::os::unix::process::CommandExt::exec(
                        &mut std::process::Command::new(exe),
                    );
                    return Err(anyhow::anyhow!("restarting: {error}"));
                }
            }
        }
        Ok(())
    }

    /// Stops the worker and leaves the socket path free.
    fn stop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            let _ = worker.stdin.write_all(b"quit\n");
            let _ = worker.child.wait();
        }
        let _ = std::fs::remove_file(omafind_client::socket_path());
    }

    fn watch_roots(&mut self) {
        let roots: Vec<PathBuf> = self
            .shared
            .state
            .lock()
            .unwrap()
            .roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        self.watcher = None;
        // One inotify watch per directory takes a while on a big tree: say so rather than look idle.
        self.shared.state.lock().unwrap().starting = true;
        let _ = self.send_status();
        let started = crate::watcher::start(roots, self.tx.clone());
        self.shared.state.lock().unwrap().starting = false;
        match started {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(error) => crate::log!("no file watcher: {error}"),
        }
    }

    fn set_roots(&mut self, folders: Vec<PathBuf>, code: Vec<PathBuf>) -> Result<()> {
        let mut roots: Vec<Root> = folders
            .into_iter()
            .map(|path| Root { path, code: false })
            .collect();
        roots.extend(code.into_iter().map(|path| Root { path, code: true }));
        {
            let mut state = self.shared.state.lock().unwrap();
            state.config.set_folders(
                &roots
                    .iter()
                    .filter(|r| !r.code)
                    .map(|r| r.path.clone())
                    .collect::<Vec<_>>(),
                &roots
                    .iter()
                    .filter(|r| r.code)
                    .map(|r| r.path.clone())
                    .collect::<Vec<_>>(),
            );
            if let Err(error) = state.config.save() {
                crate::log!("can't save config: {error:#}");
            }
            // Roots that went away take their files with them.
            for store in [&self.store, &self.code_store] {
                for (path, _) in store.roots()? {
                    if !roots.iter().any(|r| r.path == path) {
                        store.remove_missing(&path, &HashSet::new())?;
                        store.remove_root(&path)?;
                    }
                }
            }
            state.roots = roots.clone();
        }
        for root in &roots {
            let store = if root.code {
                &self.code_store
            } else {
                &self.store
            };
            store.add_root(&root.path, root.code)?;
        }
        self.watch_roots();
        self.crawl_all()
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        self.shared.state.lock().unwrap().paused = paused;
        self.store
            .set_meta("paused", if paused { "1" } else { "0" })?;
        self.apply_gate();
        self.send_status()
    }

    /// Pauses or resumes the worker to match the state, starting one when it may run and there is work.
    fn apply_gate(&mut self) {
        let may_run = {
            let state = self.shared.state.lock().unwrap();
            !state.paused && state.power_ok()
        };
        if let Some(worker) = &mut self.worker {
            let _ = worker
                .stdin
                .write_all(if may_run { b"resume\n" } else { b"pause\n" });
        } else if may_run {
            let _ = self.maybe_start_worker();
        }
    }

    fn crawl_all(&mut self) -> Result<()> {
        let (roots, excludes) = self.shared.state.lock().unwrap().crawl_paths();
        self.shared.state.lock().unwrap().crawling = true;
        self.send_status()?;
        let started = Instant::now();
        let mut total = 0;
        let mut pending = 0;
        for root in &roots {
            let (candidates, _) = crawl(root);
            let store = if root.code {
                &self.code_store
            } else {
                &self.store
            };
            let mut keep = HashSet::with_capacity(candidates.len());
            for c in candidates
                .iter()
                .filter(|c| !omafind_core::config::is_excluded(&c.path, &excludes))
            {
                let (_, changed) = store.see_file(&c.path, c.mtime, c.size as i64, c.kind)?;
                pending += changed as usize;
                keep.insert(c.path.clone());
                // A first crawl of a big home takes minutes: say how many files it has found, as indexing does.
                if self.last_status.elapsed().as_millis() >= 250 {
                    self.last_status = Instant::now();
                    let now = status(&self.shared, &self.store, &self.code_store, &self.searcher)?;
                    broadcast(&self.shared, Event::Status(Box::new(now)));
                }
            }
            total += keep.len();
            remove_missing(store, &root.path, &keep, &roots, root.code)?;
        }
        crate::log!(
            "crawled {} roots: {total} files, {pending} to index, {:.1} s",
            roots.len(),
            started.elapsed().as_secs_f64()
        );
        self.shared.state.lock().unwrap().crawling = false;
        self.maybe_start_worker()?;
        self.send_status()
    }

    /// Files the watcher saw change.
    fn changed(&mut self, mut paths: Vec<PathBuf>) -> Result<()> {
        let (roots, excludes) = self.shared.state.lock().unwrap().crawl_paths();
        // A folder moved into place may contain roots that the parent walk skips.
        for root in &roots {
            if paths
                .iter()
                .any(|p| root.path != *p && root.path.starts_with(p))
            {
                paths.push(root.path.clone());
            }
        }
        paths.sort_unstable();
        paths.dedup();
        let mut filters: Vec<_> = roots.iter().map(|r| (r, change_filter(r))).collect();
        let mut touched = 0;
        for path in paths {
            if omafind_core::config::is_excluded(&path, &excludes) {
                continue;
            }
            for (code, store) in [(false, &self.store), (true, &self.code_store)] {
                let Some((root, include)) = filters
                    .iter_mut()
                    .rfind(|(r, _)| r.code == code && path.starts_with(&r.path))
                else {
                    continue;
                };
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_dir() && include(&path, true) => {
                        // A new or renamed folder: its contents in one go.
                        let mut keep = HashSet::new();
                        let (candidates, _) = crawl_folder(root, &path);
                        for c in candidates
                            .into_iter()
                            .filter(|c| !omafind_core::config::is_excluded(&c.path, &excludes))
                        {
                            store.see_file(&c.path, c.mtime, c.size as i64, c.kind)?;
                            keep.insert(c.path);
                        }
                        remove_missing(store, &path, &keep, &roots, code)?;
                        touched += keep.len();
                    }
                    Ok(meta) if meta.is_file() => {
                        let inside_code = path.parent().is_some_and(|p| in_code_project(root, p));
                        let kind = if root.code {
                            omafind_extract::code::is_code(&path)
                                .then_some(omafind_core::FileKind::Code)
                        } else {
                            omafind_extract::classify::classify(&path)
                                .filter(|k| omafind_extract::supported(*k))
                        };
                        let wanted = kind.is_some_and(|k| {
                            !omafind_index::rules::is_secret(&path)
                                && omafind_index::rules::size_ok(k, meta.len())
                                && (!inside_code || k == omafind_core::FileKind::Screenshot)
                                && include(&path, false)
                        });
                        match (wanted, kind) {
                            (true, Some(kind)) => {
                                let mtime = meta
                                    .modified()
                                    .ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs() as i64)
                                    .unwrap_or(0);
                                store.see_file(&path, mtime, meta.len() as i64, kind)?;
                                touched += 1;
                            }
                            _ => {
                                store.remove_file(&path)?;
                            }
                        }
                    }
                    _ => {
                        // Gone (or not a plain file any more): the path itself, and everything that was under it when it
                        // was a folder.
                        let removed = store.remove_file(&path)? as usize
                            + remove_missing(store, &path, &HashSet::new(), &roots, code)?;
                        if removed > 0 {
                            crate::log!(
                                "{} gone: {removed} files dropped",
                                omafind_core::paths::tilde(&path)
                            );
                            touched += removed;
                        }
                    }
                }
            }
        }
        if touched > 0 {
            self.maybe_start_worker()?;
            self.send_status()?;
        }
        Ok(())
    }

    fn maybe_start_worker(&mut self) -> Result<()> {
        if let Some(worker) = &mut self.worker {
            // Lingering or busy: either way it will look at the queue again.
            let _ = worker.stdin.write_all(b"more\n");
            return Ok(());
        }
        {
            let state = self.shared.state.lock().unwrap();
            if state.paused || !state.power_ok() {
                return Ok(());
            }
        }
        if self.store.stats()?.pending == 0 && self.code_store.stats()?.pending == 0 {
            return Ok(());
        }
        // Without the model the worker can only exit; say so once rather than start it over and over.
        let models = omafind_core::model::dir();
        if let Err(error) = omafind_embed::Models::locate(&models) {
            let problem = format!(
                "The model files aren't in {}: `omafind setup` downloads them",
                omafind_core::paths::tilde(&models)
            );
            let mut state = self.shared.state.lock().unwrap();
            if state.problem.as_ref() != Some(&problem) {
                crate::log!("not indexing: {error:#}");
                state.problem = Some(problem);
                drop(state);
                self.send_status()?;
            }
            return Ok(());
        }
        let exe = std::env::current_exe().context("own path")?;
        let mut child = Command::new(exe)
            .arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("starting the worker")?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("omafind-worker-io".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(parsed) = serde_json::from_str::<Line>(&line)
                        && tx.send(Msg::Worker(parsed)).is_err()
                    {
                        return;
                    }
                }
                let _ = tx.send(Msg::WorkerExited);
            })?;
        self.worker = Some(Worker {
            child,
            stdin,
            ready: false,
        });
        {
            let mut state = self.shared.state.lock().unwrap();
            state.worker_running = true;
            state.problem = None;
        }
        crate::log!("worker started");
        Ok(())
    }

    fn worker_line(&mut self, line: Line) -> Result<()> {
        match line {
            Line::Ready { seconds, device } => {
                if let Some(worker) = &mut self.worker {
                    worker.ready = true;
                }
                crate::log!("worker ready in {seconds:.1} s ({device})")
            }
            Line::Reading { path, .. } => {
                self.shared.state.lock().unwrap().current = Some(path);
                self.send_status_throttled()?;
            }
            Line::Indexed { path, kind, .. } => {
                broadcast(
                    &self.shared,
                    Event::Indexed {
                        path: PathBuf::from(path),
                        kind: omafind_core::FileKind::parse(&kind)
                            .unwrap_or(omafind_core::FileKind::Doc),
                    },
                );
                self.send_status_throttled()?;
            }
            Line::Failed { path, error } => {
                crate::log!("failed {path}: {error}");
                broadcast(
                    &self.shared,
                    Event::Failed {
                        path: PathBuf::from(path),
                        error,
                    },
                );
            }
            Line::Done {
                indexed,
                failed,
                seconds,
            } => {
                crate::log!("worker done: {indexed} indexed, {failed} failed, {seconds:.1} s");
                self.shared.state.lock().unwrap().current = None;
            }
        }
        Ok(())
    }

    fn send_status(&mut self) -> Result<()> {
        self.last_status = Instant::now();
        let status = status(&self.shared, &self.store, &self.code_store, &self.searcher)?;
        broadcast(&self.shared, Event::Status(Box::new(status)));
        Ok(())
    }

    /// While indexing runs fast (small images), one status every 250 ms is plenty for a footer.
    fn send_status_throttled(&mut self) -> Result<()> {
        if self.last_status.elapsed().as_millis() >= 250 {
            self.send_status()?;
        }
        Ok(())
    }
}

#[test]
fn a_nested_root_cleans_up_its_own_files() -> Result<()> {
    let store = Store::open_in_memory()?;
    let roots = [omafind_index::Root {
        path: "/docs/archive".into(),
        code: false,
    }];
    let note = roots[0].path.join("note.md");
    store.see_file(&note, 1, 1, omafind_core::FileKind::Doc)?;

    let empty = HashSet::new();
    let parent = Path::new("/docs");
    assert_eq!(remove_missing(&store, parent, &empty, &roots, false)?, 0);
    assert_eq!(
        remove_missing(&store, &roots[0].path, &empty, &roots, false)?,
        1
    );
    Ok(())
}
