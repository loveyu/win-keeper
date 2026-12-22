use super::{
    config::{AppConfig, ToolConfig},
    logging::ToolLog,
};
use crate::platform::{AppPaths, PlatformAdapter, ProcessGuard, ProcessInfo};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Restarting,
    Crashed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "bytes")]
pub enum MemoryValue {
    Idle,
    Pending,
    Bytes(u64),
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolSnapshot {
    pub name: String,
    pub state: ToolState,
    pub pid: Option<u32>,
    pub memory: MemoryValue,
    #[serde(default)]
    pub restart_count: usize,
    #[serde(default)]
    pub started_at_unix_ms: Option<u64>,
}

#[derive(Clone)]
struct Runtime {
    state: ToolState,
    pid: Option<u32>,
    memory: MemoryValue,
    restart_count: usize,
    started_at_unix_ms: Option<u64>,
}

enum Control {
    Start,
    Stop,
    Restart,
    #[cfg(windows)]
    SampleMemory,
    Shutdown,
}

struct ToolHandle {
    config: ToolConfig,
    runtime: Arc<Mutex<Runtime>>,
    log: Arc<ToolLog>,
    control: Sender<Control>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    external_log: bool,
}

pub struct Supervisor {
    config: AppConfig,
    paths: AppPaths,
    platform: Arc<dyn PlatformAdapter>,
    tools: Vec<ToolHandle>,
    manager_memory: Arc<Mutex<MemoryValue>>,
    manager_log: Arc<ToolLog>,
    manager_started_at_unix_ms: u64,
    shutting_down: Arc<AtomicBool>,
    memory_sampling: Arc<AtomicBool>,
}

struct ManagedProcess {
    child: Child,
    guard: Box<dyn ProcessGuard>,
}

impl Supervisor {
    pub fn new(
        config: AppConfig,
        paths: AppPaths,
        platform: Arc<dyn PlatformAdapter>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&paths.state_directory)?;
        ToolLog::migrate_legacy_logs(
            &paths.log_directory,
            config.tools.iter().map(|tool| tool.name.as_str()),
        )?;
        let shutting_down = Arc::new(AtomicBool::new(false));
        let memory_sampling = Arc::new(AtomicBool::new(false));
        let manager_memory = Arc::new(Mutex::new(MemoryValue::Idle));
        schedule_initial_manager_memory_refresh(
            manager_memory.clone(),
            platform.clone(),
            shutting_down.clone(),
        );
        let manager_started_at_unix_ms = unix_ms();
        let manager_log = Arc::new(ToolLog::new_manager(
            &paths.log_directory,
            config.manager.log_buffer_lines,
            config.manager.log_buffer_bytes,
            config.manager.log_file_max_bytes,
            config.manager.log_line_max_bytes,
        )?);
        manager_log.write(
            "manager",
            &format!(
                "WinKeeper {} started, pid={}, config={}, tools={}",
                env!("CARGO_PKG_VERSION"),
                std::process::id(),
                paths.config_file.display(),
                config.tools.len()
            ),
        );
        let mut tools = Vec::with_capacity(config.tools.len());
        for tool in &config.tools {
            let runtime = Arc::new(Mutex::new(Runtime {
                state: ToolState::Stopped,
                pid: None,
                memory: MemoryValue::Idle,
                restart_count: 0,
                started_at_unix_ms: None,
            }));
            let log = Arc::new(ToolLog::new(
                &paths.log_directory,
                &tool.name,
                config.manager.log_buffer_lines,
                config.manager.log_buffer_bytes,
                config.manager.log_file_max_bytes,
                config.manager.log_line_max_bytes,
            )?);
            let (tx, rx) = mpsc::channel();
            #[cfg(windows)]
            let external_log = tool.admin;
            #[cfg(not(windows))]
            let external_log = false;
            #[cfg(windows)]
            let worker = if tool.admin {
                spawn_elevated_proxy_worker(
                    tool.clone(),
                    runtime.clone(),
                    log.clone(),
                    rx,
                    paths.state_directory.clone(),
                )
            } else {
                spawn_worker(
                    tool.clone(),
                    runtime.clone(),
                    log.clone(),
                    rx,
                    platform.clone(),
                    Duration::from_millis(config.manager.stop_timeout_ms),
                    shutting_down.clone(),
                )
            };
            #[cfg(not(windows))]
            let worker = spawn_worker(
                tool.clone(),
                runtime.clone(),
                log.clone(),
                rx,
                platform.clone(),
                Duration::from_millis(config.manager.stop_timeout_ms),
                shutting_down.clone(),
            );
            let handle = ToolHandle {
                config: tool.clone(),
                runtime,
                log,
                control: tx,
                worker: Mutex::new(Some(worker)),
                external_log,
            };
            tools.push(handle);
        }
        Ok(Self {
            config,
            paths,
            platform,
            tools,
            manager_memory,
            manager_log,
            manager_started_at_unix_ms,
            shutting_down,
            memory_sampling,
        })
    }

    pub fn snapshots(&self) -> Vec<ToolSnapshot> {
        self.tools
            .iter()
            .map(|tool| {
                let runtime = tool.runtime.lock().unwrap();
                ToolSnapshot {
                    name: tool.config.name.clone(),
                    state: runtime.state,
                    pid: runtime.pid,
                    memory: runtime.memory,
                    restart_count: runtime.restart_count,
                    started_at_unix_ms: runtime.started_at_unix_ms,
                }
            })
            .collect()
    }

    pub fn manager_memory(&self) -> MemoryValue {
        *self.manager_memory.lock().unwrap()
    }

    pub fn process_tree(&self, index: usize) -> Result<(String, Vec<ProcessInfo>)> {
        let (name, pid) = if let Some(tool) = self.tools.get(index) {
            (tool.config.name.clone(), tool.runtime.lock().unwrap().pid)
        } else if index == self.tools.len() {
            ("WinKeeper".into(), Some(std::process::id()))
        } else {
            anyhow::bail!("invalid tool index");
        };
        let pid = pid.context("process is not running")?;
        Ok((name, self.platform.process_tree(pid)?))
    }

    pub fn config_path(&self) -> &Path {
        &self.paths.config_file
    }
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }
    pub fn start(&self, index: usize) {
        self.log_tool_request(index, "start");
        self.send(index, Control::Start);
    }
    pub fn stop(&self, index: usize) {
        self.log_tool_request(index, "stop");
        self.send(index, Control::Stop);
    }
    pub fn restart(&self, index: usize) {
        self.log_tool_request(index, "restart");
        self.send(index, Control::Restart);
    }
    pub fn tool_started_at_unix_ms(&self, index: usize) -> Option<u64> {
        if let Some(tool) = self.tools.get(index) {
            tool.runtime.lock().unwrap().started_at_unix_ms
        } else if index == self.tools.len() {
            Some(self.manager_started_at_unix_ms)
        } else {
            None
        }
    }

    pub fn log_manager(&self, channel: &str, message: &str) {
        self.manager_log.write(channel, message);
    }

    pub fn start_all(&self) {
        self.manager_log.write("ui", "start all requested");
        for tool in &self.tools {
            let state = tool.runtime.lock().unwrap().state;
            if matches!(state, ToolState::Stopped | ToolState::Crashed) {
                let _ = tool.control.send(Control::Start);
            }
        }
    }
    pub fn stop_all(&self) {
        self.manager_log.write("ui", "stop all requested");
        for tool in &self.tools {
            let state = tool.runtime.lock().unwrap().state;
            if matches!(
                state,
                ToolState::Starting | ToolState::Running | ToolState::Restarting
            ) {
                let _ = tool.control.send(Control::Stop);
            }
        }
    }
    pub fn restart_all(&self) {
        self.manager_log.write("ui", "restart all requested");
        for tool in &self.tools {
            let state = tool.runtime.lock().unwrap().state;
            if matches!(
                state,
                ToolState::Starting | ToolState::Running | ToolState::Restarting
            ) {
                let _ = tool.control.send(Control::Restart);
            }
        }
    }

    pub fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.manager_log
            .write("manager", "WinKeeper is shutting down");
        for tool in &self.tools {
            let _ = tool.control.send(Control::Shutdown);
        }
        for tool in &self.tools {
            if let Some(worker) = tool.worker.lock().unwrap().take() {
                let _ = worker.join();
            }
        }
    }

    pub fn log_snapshot_if_changed(
        &self,
        index: usize,
        last_revision: Option<u64>,
        chinese: bool,
    ) -> Option<(u64, String)> {
        if let Some(tool) = self.tools.get(index) {
            if tool.external_log {
                tool.log
                    .snapshot_external_if_changed(last_revision, chinese)
            } else {
                tool.log.snapshot_if_changed(last_revision, chinese)
            }
        } else if index == self.tools.len() {
            self.manager_log.snapshot_if_changed(last_revision, chinese)
        } else {
            Some((0, String::new()))
        }
    }

    pub fn open_log(&self, index: usize) -> Result<()> {
        if let Some(tool) = self.tools.get(index) {
            self.platform.open_path(tool.log.path())
        } else if index == self.tools.len() {
            self.platform.open_path(self.manager_log.path())
        } else {
            anyhow::bail!("invalid tool index")
        }
    }

    pub fn open_workdir(&self, index: usize) -> Result<()> {
        let path = if let Some(tool) = self.tools.get(index) {
            resolve_tool_workdir(&tool.config)
        } else if index == self.tools.len() {
            std::env::current_exe()
                .context("failed to resolve WinKeeper executable path")?
                .parent()
                .context("WinKeeper executable has no parent directory")?
                .to_path_buf()
        } else {
            anyhow::bail!("invalid tool index")
        };
        self.platform.open_path(&path)
    }

    pub fn open_config(&self) -> Result<()> {
        self.platform.open_path(&self.paths.config_file)
    }

    pub fn sample_memory(&self) {
        if self.memory_sampling.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.manager_memory.lock().unwrap() = MemoryValue::Pending;
        let mut targets = Vec::new();
        #[cfg(windows)]
        let mut elevated_sample_sent = false;
        for tool in &self.tools {
            #[cfg(windows)]
            if tool.config.admin {
                let mut runtime = tool.runtime.lock().unwrap();
                if runtime.state == ToolState::Running {
                    runtime.memory = MemoryValue::Pending;
                    if !elevated_sample_sent {
                        let _ = tool.control.send(Control::SampleMemory);
                        elevated_sample_sent = true;
                    }
                } else {
                    runtime.memory = MemoryValue::Idle;
                }
                continue;
            }
            let pid = {
                let mut runtime = tool.runtime.lock().unwrap();
                if runtime.state == ToolState::Running {
                    runtime.memory = MemoryValue::Pending;
                    runtime.pid
                } else {
                    runtime.memory = MemoryValue::Idle;
                    None
                }
            };
            if let Some(pid) = pid {
                targets.push((pid, tool.runtime.clone()));
            }
        }

        let platform = self.platform.clone();
        let manager_memory = self.manager_memory.clone();
        let memory_sampling = self.memory_sampling.clone();
        let shutting_down = self.shutting_down.clone();
        let spawned = thread::Builder::new()
            .name("memory-sampler".into())
            .spawn(move || {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = ResetFlag(memory_sampling);
                let manager_value = platform
                    .process_tree_memory_usage(std::process::id())
                    .map(MemoryValue::Bytes)
                    .unwrap_or(MemoryValue::Unavailable);
                *manager_memory.lock().unwrap() = manager_value;
                for (pid, runtime) in targets {
                    if shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    let value = platform
                        .process_tree_memory_usage(pid)
                        .map(MemoryValue::Bytes)
                        .unwrap_or(MemoryValue::Unavailable);
                    let mut current = runtime.lock().unwrap();
                    if current.pid == Some(pid) {
                        current.memory = value;
                    }
                }
            });
        if spawned.is_err() {
            self.memory_sampling.store(false, Ordering::Release);
            *self.manager_memory.lock().unwrap() = MemoryValue::Unavailable;
        }
    }

    pub fn minimize_to_tray(&self) -> bool {
        self.config.manager.minimize_to_tray
    }

    pub fn configured_chinese(&self) -> Option<bool> {
        self.config
            .manager
            .lang
            .as_deref()
            .and_then(super::config::configured_chinese)
    }

    pub fn take_activation_request(&self) -> bool {
        super::single_instance::SingleInstanceGuard::take_activation_request(
            &self.paths.state_directory,
        )
        .unwrap_or(false)
    }

    fn send(&self, index: usize, control: Control) {
        if let Some(tool) = self.tools.get(index) {
            let _ = tool.control.send(control);
        }
    }

    fn log_tool_request(&self, index: usize, action: &str) {
        if let Some(tool) = self.tools.get(index) {
            self.manager_log.write(
                "ui",
                &format!("{action} requested for {}", tool.config.name),
            );
        }
    }
}

fn resolve_tool_workdir(config: &ToolConfig) -> PathBuf {
    config
        .workdir
        .as_deref()
        .map(str::trim)
        .filter(|workdir| !workdir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(&config.command)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        })
}

fn spawn_worker(
    config: ToolConfig,
    runtime: Arc<Mutex<Runtime>>,
    log: Arc<ToolLog>,
    receiver: Receiver<Control>,
    platform: Arc<dyn PlatformAdapter>,
    stop_timeout: Duration,
    shutting_down: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(format!("supervisor-{}", config.name))
        .spawn(move || {
            worker_loop(
                config,
                runtime,
                log,
                receiver,
                platform,
                stop_timeout,
                shutting_down,
            )
        })
        .expect("failed to create supervisor thread")
}

fn worker_loop(
    config: ToolConfig,
    runtime: Arc<Mutex<Runtime>>,
    log: Arc<ToolLog>,
    receiver: Receiver<Control>,
    platform: Arc<dyn PlatformAdapter>,
    stop_timeout: Duration,
    shutting_down: Arc<AtomicBool>,
) {
    let mut process: Option<ManagedProcess> = None;
    let mut desired_running = config.auto_start;
    let mut next_start = if desired_running {
        Some(Instant::now())
    } else {
        None
    };
    let mut restarts = VecDeque::new();
    let mut has_started_once = false;

    let handle_control = |control: Control,
                          process: &mut Option<ManagedProcess>,
                          desired_running: &mut bool,
                          next_start: &mut Option<Instant>,
                          restarts: &mut VecDeque<Instant>|
     -> bool {
        match control {
            Control::Start => {
                *desired_running = true;
                if process.is_none() {
                    *next_start = Some(Instant::now());
                    restarts.clear();
                    runtime.lock().unwrap().restart_count = 0;
                }
                false
            }
            Control::Stop => {
                *desired_running = false;
                *next_start = None;
                stop_process(process, &runtime, &log, stop_timeout, ToolState::Stopped);
                false
            }
            Control::Restart => {
                *desired_running = true;
                *next_start = Some(Instant::now());
                let mut state = runtime.lock().unwrap();
                state.state = ToolState::Restarting;
                if process.is_some() {
                    state.restart_count += 1;
                }
                drop(state);
                stop_process(process, &runtime, &log, stop_timeout, ToolState::Restarting);
                false
            }
            #[cfg(windows)]
            Control::SampleMemory => false,
            Control::Shutdown => {
                *desired_running = false;
                *next_start = None;
                stop_process(process, &runtime, &log, stop_timeout, ToolState::Stopped);
                true
            }
        }
    };

    loop {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(control) => {
                if handle_control(
                    control,
                    &mut process,
                    &mut desired_running,
                    &mut next_start,
                    &mut restarts,
                ) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_process(
                    &mut process,
                    &runtime,
                    &log,
                    stop_timeout,
                    ToolState::Stopped,
                );
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        // 停机等待期间可能已入队新的 Stop/Shutdown 指令，启动前先排空队列避免误拉进程
        let mut should_exit = false;
        loop {
            match receiver.try_recv() {
                Ok(control) => {
                    if handle_control(
                        control,
                        &mut process,
                        &mut desired_running,
                        &mut next_start,
                        &mut restarts,
                    ) {
                        should_exit = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    stop_process(
                        &mut process,
                        &runtime,
                        &log,
                        stop_timeout,
                        ToolState::Stopped,
                    );
                    should_exit = true;
                    break;
                }
            }
        }
        if should_exit {
            break;
        }

        if let Some(active) = process.as_mut() {
            if let Err(error) = active.guard.check_health() {
                log.write(
                    "manager",
                    &format!("managed process protection is degraded: {error:#}"),
                );
            }
            match active.child.try_wait() {
                Ok(Some(status)) => {
                    log.write("manager", &format!("process exited with {status}"));
                    stop_remaining_process_tree(active.guard.as_ref(), &log, stop_timeout);
                    process = None;
                    let mut state = runtime.lock().unwrap();
                    state.pid = None;
                    state.memory = MemoryValue::Idle;
                    state.started_at_unix_ms = None;
                    if desired_running && config.auto_restart {
                        let now = Instant::now();
                        let window = Duration::from_secs(config.restart_window_seconds);
                        while restarts
                            .front()
                            .is_some_and(|time| now.duration_since(*time) > window)
                        {
                            restarts.pop_front();
                        }
                        if restarts.len() >= config.max_restart_count {
                            state.state = ToolState::Crashed;
                            desired_running = false;
                            next_start = None;
                            log.write(
                                "manager",
                                "automatic restart limit reached; tool marked Crashed",
                            );
                        } else {
                            restarts.push_back(now);
                            state.restart_count += 1;
                            state.state = ToolState::Restarting;
                            next_start = Some(now + Duration::from_millis(config.restart_delay_ms));
                            log.write("manager", "scheduled automatic restart");
                        }
                    } else {
                        desired_running = false;
                        next_start = None;
                        state.state = if status.success() {
                            ToolState::Stopped
                        } else {
                            ToolState::Crashed
                        };
                    }
                }
                Ok(None) => {}
                Err(error) => log.write("manager", &format!("failed to query process: {error}")),
            }
        }

        if process.is_none()
            && desired_running
            && next_start.is_some_and(|deadline| Instant::now() >= deadline)
        {
            next_start = None;
            match start_process(&config, &runtime, &log, platform.as_ref(), stop_timeout) {
                Ok(started) => {
                    let delays = if has_started_once {
                        vec![Duration::from_secs(5)]
                    } else {
                        vec![Duration::from_secs(5), Duration::from_secs(10)]
                    };
                    schedule_tool_memory_refresh(
                        started.child.id(),
                        runtime.clone(),
                        platform.clone(),
                        shutting_down.clone(),
                        delays,
                    );
                    has_started_once = true;
                    process = Some(started);
                }
                Err(error) => {
                    log.write("manager", &format!("failed to start: {error:#}"));
                    let mut state = runtime.lock().unwrap();
                    state.state = ToolState::Crashed;
                    if config.auto_restart {
                        let now = Instant::now();
                        while restarts.front().is_some_and(|time| {
                            now.duration_since(*time)
                                > Duration::from_secs(config.restart_window_seconds)
                        }) {
                            restarts.pop_front();
                        }
                        if restarts.len() < config.max_restart_count {
                            restarts.push_back(now);
                            state.restart_count += 1;
                            state.state = ToolState::Restarting;
                            next_start = Some(now + Duration::from_millis(config.restart_delay_ms));
                        } else {
                            desired_running = false;
                        }
                    } else {
                        desired_running = false;
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
fn spawn_elevated_proxy_worker(
    config: ToolConfig,
    runtime: Arc<Mutex<Runtime>>,
    log: Arc<ToolLog>,
    receiver: Receiver<Control>,
    state_directory: PathBuf,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(format!("elevated-proxy-{}", config.name))
        .spawn(move || {
            use crate::core::elevated::{ElevatedCommand, read_state, resend_command, send_command};

            let mut desired_running = config.auto_start;
            let mut unavailable_since = Some(Instant::now());
            let mut helper_started_unix_ms = None;
            let mut pending_command: Option<(u64, ElevatedCommand, Instant)> = None;
            let mut last_state_error = None;
            let mut desired_state_satisfied = false;
            let mut last_desired_issue = None;
            if desired_running {
                runtime.lock().unwrap().state = ToolState::Starting;
                match send_command(&state_directory, &config.name, ElevatedCommand::Start) {
                    Ok(id) => {
                        let issued = Instant::now();
                        pending_command = Some((id, ElevatedCommand::Start, issued));
                        last_desired_issue = Some(issued);
                    }
                    Err(error) => {
                        log.write(
                            "manager",
                            &format!("failed to contact elevated helper: {error:#}"),
                        );
                    }
                }
            }

            loop {
                match receiver.recv_timeout(Duration::from_millis(250)) {
                    Ok(Control::Start) => {
                        desired_running = true;
                        desired_state_satisfied = false;
                        runtime.lock().unwrap().state = ToolState::Starting;
                        pending_command = queue_elevated_command(
                            &state_directory,
                            &config.name,
                            ElevatedCommand::Start,
                            &log,
                        );
                        last_desired_issue = Some(Instant::now());
                    }
                    Ok(Control::Stop) => {
                        desired_running = false;
                        desired_state_satisfied = false;
                        runtime.lock().unwrap().state = ToolState::Stopping;
                        pending_command = queue_elevated_command(
                            &state_directory,
                            &config.name,
                            ElevatedCommand::Stop,
                            &log,
                        );
                        last_desired_issue = Some(Instant::now());
                    }
                    Ok(Control::Restart) => {
                        desired_running = true;
                        desired_state_satisfied = false;
                        runtime.lock().unwrap().state = ToolState::Restarting;
                        pending_command = queue_elevated_command(
                            &state_directory,
                            &config.name,
                            ElevatedCommand::Restart,
                            &log,
                        );
                        last_desired_issue = Some(Instant::now());
                    }
                    Ok(Control::SampleMemory) => {
                        let _ = queue_elevated_command(
                            &state_directory,
                            &config.name,
                            ElevatedCommand::SampleMemory,
                            &log,
                        );
                    }
                    Ok(Control::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let active = desired_running
                            || matches!(
                                runtime.lock().unwrap().state,
                                ToolState::Starting | ToolState::Running | ToolState::Restarting
                            );
                        if active {
                            let _ = queue_elevated_command(
                                &state_directory,
                                &config.name,
                                ElevatedCommand::Stop,
                                &log,
                            );
                        }
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }

                match read_state(&state_directory, &config.name) {
                    Ok(Some(state)) if state.is_fresh() => {
                        unavailable_since = None;
                        last_state_error = None;
                        let helper_first_seen = helper_started_unix_ms.is_none();
                        let helper_changed = helper_started_unix_ms
                            .replace(state.helper_started_unix_ms)
                            .is_some_and(|previous| previous != state.helper_started_unix_ms);
                        if pending_command
                            .as_ref()
                            .is_some_and(|(id, _, _)| state.acknowledged_command_id >= *id)
                        {
                            pending_command = None;
                        }
                        let state_matches_desired = if desired_running {
                            state.snapshot.state == ToolState::Running
                        } else {
                            state.snapshot.state == ToolState::Stopped
                        };
                        if !desired_state_satisfied && state_matches_desired {
                            desired_state_satisfied = true;
                        }
                        if helper_changed {
                            desired_state_satisfied = false;
                            let command = if desired_running {
                                ElevatedCommand::Start
                            } else {
                                ElevatedCommand::Stop
                            };
                            pending_command = queue_elevated_command(
                                &state_directory,
                                &config.name,
                                command,
                                &log,
                            );
                            last_desired_issue = Some(Instant::now());
                            log.write(
                                "manager",
                                "elevated helper restarted; desired state was reissued",
                            );
                        } else if helper_first_seen
                            && !state_matches_desired
                            && pending_command.is_none()
                        {
                            let command = if desired_running {
                                ElevatedCommand::Start
                            } else {
                                ElevatedCommand::Stop
                            };
                            pending_command = queue_elevated_command(
                                &state_directory,
                                &config.name,
                                command,
                                &log,
                            );
                            last_desired_issue = Some(Instant::now());
                        } else if let Some((id, command, sent_at)) = pending_command
                            && state.acknowledged_command_id < id
                            && sent_at.elapsed() >= Duration::from_secs(2)
                        {
                            match resend_command(
                                &state_directory,
                                &config.name,
                                id,
                                command,
                            ) {
                                Ok(()) => {
                                    let issued = Instant::now();
                                    pending_command = Some((id, command, issued));
                                    last_desired_issue = Some(issued);
                                    log.write(
                                        "manager",
                                        "elevated command was not acknowledged; command was reissued",
                                    );
                                }
                                Err(error) => {
                                    let issued = Instant::now();
                                    pending_command = Some((id, command, issued));
                                    last_desired_issue = Some(issued);
                                    log.write(
                                        "manager",
                                        &format!("failed to reissue elevated command: {error:#}"),
                                    );
                                }
                            }
                        }
                        if pending_command.is_none()
                            && !desired_state_satisfied
                            && !state_matches_desired
                            && last_desired_issue
                                .is_none_or(|issued| issued.elapsed() >= Duration::from_secs(8))
                        {
                            let command = if desired_running {
                                ElevatedCommand::Start
                            } else {
                                ElevatedCommand::Stop
                            };
                            pending_command = queue_elevated_command(
                                &state_directory,
                                &config.name,
                                command,
                                &log,
                            );
                            last_desired_issue = Some(Instant::now());
                            log.write(
                                "manager",
                                "elevated state did not reach the requested value; desired state was reconciled",
                            );
                        }
                        let mut current = runtime.lock().unwrap();
                        if pending_command.is_none() {
                            current.state = state.snapshot.state;
                        }
                        current.pid = state.snapshot.pid;
                        current.memory = state.snapshot.memory;
                        current.restart_count = state.snapshot.restart_count;
                        current.started_at_unix_ms = state.snapshot.started_at_unix_ms;
                    }
                    Ok(_) => {
                        let since = unavailable_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(8) {
                            let mut current = runtime.lock().unwrap();
                            current.state = if desired_running {
                                ToolState::Crashed
                            } else {
                                ToolState::Stopped
                            };
                            current.pid = None;
                            current.memory = MemoryValue::Unavailable;
                            current.started_at_unix_ms = None;
                        }
                    }
                    Err(error) => {
                        let message = format!("failed to read elevated helper state: {error:#}");
                        if last_state_error.as_deref() != Some(message.as_str()) {
                            log.write("manager", &message);
                            last_state_error = Some(message);
                        }
                        let since = unavailable_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(8) {
                            let mut current = runtime.lock().unwrap();
                            current.state = if desired_running {
                                ToolState::Crashed
                            } else {
                                ToolState::Stopped
                            };
                            current.pid = None;
                            current.memory = MemoryValue::Unavailable;
                            current.started_at_unix_ms = None;
                        }
                    }
                }
            }
        })
        .expect("failed to create elevated proxy thread")
}

#[cfg(windows)]
fn queue_elevated_command(
    state_directory: &Path,
    tool_name: &str,
    command: crate::core::elevated::ElevatedCommand,
    log: &ToolLog,
) -> Option<(u64, crate::core::elevated::ElevatedCommand, Instant)> {
    match crate::core::elevated::send_command(state_directory, tool_name, command) {
        Ok(id) => Some((id, command, Instant::now())),
        Err(error) => {
            log.write(
                "manager",
                &format!("failed to queue elevated command: {error:#}"),
            );
            None
        }
    }
}

fn start_process(
    config: &ToolConfig,
    runtime: &Arc<Mutex<Runtime>>,
    log: &Arc<ToolLog>,
    platform: &dyn PlatformAdapter,
    stop_timeout: Duration,
) -> Result<ManagedProcess> {
    runtime.lock().unwrap().state = ToolState::Starting;
    let mut command = Command::new(&config.command);
    command.args(&config.args);
    if let Some(workdir) = &config.workdir {
        if !Path::new(workdir).is_dir() {
            anyhow::bail!("working directory does not exist: {workdir}");
        }
        command.current_dir(workdir);
    }
    let mut guard = platform.prepare_command(&mut command, config, stop_timeout)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to execute {}", config.command))?;
    // 在 guard.attach 之前接管管道，避免快速退出或 attach 失败时丢失早期报错输出
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, "stdout", &config.name, log.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, "stderr", &config.name, log.clone());
    }
    if let Err(error) = guard.attach(&child) {
        let _ = guard.force_stop();
        let _ = child.kill();
        if wait_for_child_exit(&mut child, Duration::from_secs(2)).is_none() {
            spawn_child_reaper(child);
        }
        return Err(error);
    }
    let pid = child.id();
    {
        let mut state = runtime.lock().unwrap();
        state.state = ToolState::Running;
        state.pid = Some(pid);
        state.memory = MemoryValue::Idle;
        state.started_at_unix_ms = Some(unix_ms());
    }
    log.write("manager", &format!("process started, pid={pid}"));
    Ok(ManagedProcess { child, guard })
}

fn stop_remaining_process_tree(guard: &dyn ProcessGuard, log: &ToolLog, timeout: Duration) {
    match guard.is_tree_running() {
        Ok(false) => return,
        Ok(true) => {}
        Err(error) => log.write(
            "manager",
            &format!("failed to query remaining process tree: {error:#}"),
        ),
    }
    log.write(
        "manager",
        "root process exited; stopping remaining process tree",
    );
    let graceful = match guard.request_graceful_stop() {
        Ok(graceful) => graceful,
        Err(error) => {
            log.write(
                "manager",
                &format!("failed to request graceful process-tree stop: {error:#}"),
            );
            false
        }
    };
    if graceful {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !guard.is_tree_running().unwrap_or(true) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    if guard.is_tree_running().unwrap_or(true)
        && let Err(error) = guard.force_stop()
    {
        log.write(
            "manager",
            &format!("failed to stop remaining process tree: {error:#}"),
        );
    }
}

fn spawn_reader(
    reader: impl std::io::Read + Send + 'static,
    channel: &'static str,
    tool_name: &str,
    log: Arc<ToolLog>,
) {
    let _ = thread::Builder::new()
        .name(format!("{channel}-{tool_name}"))
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            loop {
                match read_capped_line(&mut reader, log.max_line_bytes()) {
                    Ok(None) => break,
                    Ok(Some((bytes, truncated))) => {
                        let mut text = String::from_utf8_lossy(&bytes)
                            .trim_end_matches(['\r', '\n'])
                            .to_owned();
                        if truncated {
                            text.push_str(" …[output line truncated]");
                        }
                        log.write(channel, &text);
                    }
                    Err(error) => {
                        log.write("manager", &format!("{channel} read failed: {error}"));
                        break;
                    }
                }
            }
        });
}

fn read_capped_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let mut output = Vec::with_capacity(max_bytes.min(8 * 1024));
    let mut truncated = false;
    let mut observed = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return if observed {
                Ok(Some((output, truncated)))
            } else {
                Ok(None)
            };
        }
        observed = true;
        let end = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(buffer.len(), |index| index + 1);
        let available = max_bytes.saturating_sub(output.len());
        let copied = end.min(available);
        output.extend_from_slice(&buffer[..copied]);
        if copied < end {
            truncated = true;
        }
        let found_newline = buffer.get(end.saturating_sub(1)) == Some(&b'\n');
        reader.consume(end);
        if found_newline {
            return Ok(Some((output, truncated)));
        }
    }
}

fn stop_process(
    process: &mut Option<ManagedProcess>,
    runtime: &Arc<Mutex<Runtime>>,
    log: &Arc<ToolLog>,
    timeout: Duration,
    final_state: ToolState,
) {
    let Some(mut active) = process.take() else {
        let mut state = runtime.lock().unwrap();
        state.state = final_state;
        state.pid = None;
        state.memory = MemoryValue::Idle;
        state.started_at_unix_ms = None;
        return;
    };
    runtime.lock().unwrap().state = ToolState::Stopping;
    let graceful = match active.guard.request_graceful_stop() {
        Ok(graceful) => graceful,
        Err(error) => {
            log.write(
                "manager",
                &format!("failed to request graceful stop: {error:#}"),
            );
            false
        }
    };
    if graceful {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let _ = active.child.try_wait();
            if !active.guard.is_tree_running().unwrap_or(true) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = active.child.try_wait();
    let mut force_failed = false;
    if active.guard.is_tree_running().unwrap_or(true) {
        log.write(
            "manager",
            "graceful stop timed out; forcing process tree stop",
        );
        if let Err(error) = active.guard.force_stop() {
            log.write("manager", &format!("force stop failed: {error:#}"));
            force_failed = true;
        }
    }
    let reap_timeout = Duration::from_secs(2);
    if (force_failed || wait_for_child_exit(&mut active.child, reap_timeout).is_none())
        && let Err(error) = active.child.kill()
        && active.child.try_wait().ok().flatten().is_none()
    {
        log.write(
            "manager",
            &format!("direct child kill fallback failed: {error}"),
        );
    }
    if wait_for_child_exit(&mut active.child, reap_timeout).is_none() {
        log.write(
            "manager",
            "child did not exit within the reap deadline; detached reaper will collect it",
        );
        let ManagedProcess { child, guard } = active;
        drop(guard);
        spawn_child_reaper(child);
    }
    let mut state = runtime.lock().unwrap();
    state.state = final_state;
    state.pid = None;
    state.memory = MemoryValue::Idle;
    state.started_at_unix_ms = None;
    log.write("manager", "process stopped");
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or(Instant::now());
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => return None,
        }
    }
}

fn spawn_child_reaper(mut child: Child) {
    let _ = thread::Builder::new()
        .name("managed-child-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sleep_unless_shutdown(deadline: Instant, shutting_down: &AtomicBool) -> bool {
    while Instant::now() < deadline {
        if shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(200)));
    }
    !shutting_down.load(Ordering::Acquire)
}

fn schedule_initial_manager_memory_refresh(
    manager_memory: Arc<Mutex<MemoryValue>>,
    platform: Arc<dyn PlatformAdapter>,
    shutting_down: Arc<AtomicBool>,
) {
    let _ = thread::Builder::new()
        .name("manager-initial-memory".into())
        .spawn(move || {
            let started = Instant::now();
            for delay in [Duration::from_secs(5), Duration::from_secs(10)] {
                if !sleep_unless_shutdown(started + delay, &shutting_down) {
                    return;
                }
                {
                    let mut current = manager_memory.lock().unwrap();
                    if *current == MemoryValue::Idle {
                        *current = MemoryValue::Pending;
                    }
                }
                let value = platform
                    .process_tree_memory_usage(std::process::id())
                    .map(MemoryValue::Bytes)
                    .unwrap_or(MemoryValue::Unavailable);
                *manager_memory.lock().unwrap() = value;
            }
        });
}

fn schedule_tool_memory_refresh(
    pid: u32,
    runtime: Arc<Mutex<Runtime>>,
    platform: Arc<dyn PlatformAdapter>,
    shutting_down: Arc<AtomicBool>,
    delays: Vec<Duration>,
) {
    let _ = thread::Builder::new()
        .name("tool-memory-refresh".into())
        .spawn(move || {
            let started = Instant::now();
            for delay in delays {
                if !sleep_unless_shutdown(started + delay, &shutting_down) {
                    return;
                }
                {
                    let mut current = runtime.lock().unwrap();
                    if current.pid != Some(pid) {
                        return;
                    }
                    if current.memory == MemoryValue::Idle {
                        current.memory = MemoryValue::Pending;
                    }
                }
                let value = platform
                    .process_tree_memory_usage(pid)
                    .map(MemoryValue::Bytes)
                    .unwrap_or(MemoryValue::Unavailable);
                let mut current = runtime.lock().unwrap();
                if current.pid != Some(pid) {
                    return;
                }
                current.memory = value;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_reader_discards_the_remainder_of_an_oversized_line() {
        let input = b"abcdefghijklmnopqrstuvwxyz\nnext\n";
        let mut reader = BufReader::new(&input[..]);
        let (first, truncated) = read_capped_line(&mut reader, 8).unwrap().unwrap();
        let (second, second_truncated) = read_capped_line(&mut reader, 8).unwrap().unwrap();

        assert_eq!(first, b"abcdefgh");
        assert!(truncated);
        assert_eq!(second, b"next\n");
        assert!(!second_truncated);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_tree_stop_cannot_block_child_reaping_forever() {
        struct FailingGuard;

        impl ProcessGuard for FailingGuard {
            fn attach(&mut self, _child: &Child) -> Result<()> {
                Ok(())
            }

            fn request_graceful_stop(&self) -> Result<bool> {
                Ok(false)
            }

            fn is_tree_running(&self) -> Result<bool> {
                Ok(true)
            }

            fn force_stop(&self) -> Result<()> {
                anyhow::bail!("injected force-stop failure")
            }
        }

        let directory = std::env::temp_dir().join(format!(
            "winkeeper-stop-test-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let log = Arc::new(
            ToolLog::new(&directory, "stop-test", 100, 64 * 1024, 1024 * 1024, 4096).unwrap(),
        );
        let runtime = Arc::new(Mutex::new(Runtime {
            state: ToolState::Running,
            pid: None,
            memory: MemoryValue::Idle,
            restart_count: 0,
            started_at_unix_ms: None,
        }));
        let child = Command::new("/usr/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        runtime.lock().unwrap().pid = Some(pid);
        let mut process = Some(ManagedProcess {
            child,
            guard: Box::new(FailingGuard),
        });
        let started = Instant::now();

        stop_process(
            &mut process,
            &runtime,
            &log,
            Duration::from_millis(100),
            ToolState::Stopped,
        );

        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(process.is_none());
        assert_eq!(runtime.lock().unwrap().state, ToolState::Stopped);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn resolve_tool_workdir_handles_bare_command_name() {
        let config = ToolConfig {
            name: "python".into(),
            command: "python3".into(),
            workdir: None,
            ..ToolConfig::default()
        };
        let workdir = resolve_tool_workdir(&config);
        assert!(!workdir.as_os_str().is_empty());
    }

    #[cfg(target_os = "linux")]
    struct DirectAdapter;

    #[cfg(target_os = "linux")]
    struct DirectGuard(std::sync::atomic::AtomicI32);

    #[cfg(target_os = "linux")]
    impl ProcessGuard for DirectGuard {
        fn attach(&mut self, child: &Child) -> Result<()> {
            self.0.store(child.id() as i32, Ordering::Release);
            Ok(())
        }

        fn request_graceful_stop(&self) -> Result<bool> {
            let pid = self.0.load(Ordering::Acquire);
            if pid > 0 {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
            Ok(true)
        }

        fn is_tree_running(&self) -> Result<bool> {
            let pid = self.0.load(Ordering::Acquire);
            if pid <= 0 {
                return Ok(false);
            }
            Ok(matches!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Ok(()) | Err(nix::errno::Errno::EPERM)
            ))
        }

        fn force_stop(&self) -> Result<()> {
            let pid = self.0.load(Ordering::Acquire);
            if pid > 0 {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    impl PlatformAdapter for DirectAdapter {
        fn prepare_command(
            &self,
            _command: &mut Command,
            _config: &ToolConfig,
            _stop_timeout: Duration,
        ) -> Result<Box<dyn ProcessGuard>> {
            Ok(Box::new(DirectGuard(std::sync::atomic::AtomicI32::new(0))))
        }

        fn memory_usage(&self, _pid: u32) -> Result<u64> {
            Ok(1024)
        }

        fn process_tree(&self, root_pid: u32) -> Result<Vec<ProcessInfo>> {
            Ok(vec![ProcessInfo {
                pid: root_pid,
                parent_pid: 1,
                depth: 0,
                name: "test".into(),
                memory_bytes: Some(1024),
            }])
        }

        fn open_path(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_restart_disabled_does_not_restart_after_start_while_running() {
        let directory = std::env::temp_dir().join(format!(
            "winkeeper-no-autorestart-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let paths = AppPaths {
            config_file: directory.join("config.toml"),
            log_directory: directory.join("logs"),
            state_directory: directory.join("state"),
        };
        let config = AppConfig {
            manager: Default::default(),
            tools: vec![ToolConfig {
                name: "oneshot".into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 0.3".into()],
                auto_start: true,
                auto_restart: false,
                ..ToolConfig::default()
            }],
        };
        let supervisor = Supervisor::new(config, paths, Arc::new(DirectAdapter)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.snapshots()[0].state != ToolState::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Running);

        // 模拟运行期再次触发 Start，验证进程退出后不会违背 auto_restart=false 自动重启
        supervisor.start(0);
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.snapshots()[0].state != ToolState::Stopped
            && Instant::now() < exit_deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Stopped);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Stopped);
        assert_eq!(supervisor.snapshots()[0].restart_count, 0);

        supervisor.shutdown();
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_followed_by_stop_does_not_relaunch_process() {
        let directory = std::env::temp_dir().join(format!(
            "winkeeper-restart-stop-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let paths = AppPaths {
            config_file: directory.join("config.toml"),
            log_directory: directory.join("logs"),
            state_directory: directory.join("state"),
        };
        let config = AppConfig {
            manager: Default::default(),
            tools: vec![ToolConfig {
                name: "sleeper".into(),
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap 'sleep 0.3; exit 0' TERM; sleep 30 & wait".into(),
                ],
                auto_start: true,
                auto_restart: false,
                ..ToolConfig::default()
            }],
        };
        let supervisor = Supervisor::new(config, paths, Arc::new(DirectAdapter)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.snapshots()[0].state != ToolState::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Running);

        supervisor.restart(0);
        thread::sleep(Duration::from_millis(30));
        supervisor.stop(0);

        let stop_deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.snapshots()[0].state != ToolState::Stopped
            && Instant::now() < stop_deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Stopped);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(supervisor.snapshots()[0].state, ToolState::Stopped);
        assert!(supervisor.snapshots()[0].pid.is_none());

        supervisor.shutdown();
        let _ = std::fs::remove_dir_all(directory);
    }
}
