use super::{
    AppPaths, PlatformAdapter, ProcessEntry, ProcessGuard, ProcessInfo, build_process_tree,
};
use crate::core::config::ToolConfig;
use anyhow::{Context, Result, bail};
use std::{
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
            RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
        },
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenProcess, OpenThread,
            PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
            ResumeThread, THREAD_SUSPEND_RESUME,
        },
    },
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW, SW_SHOWNORMAL},
    },
};

pub struct WindowsAdapter;

struct JobObject {
    handle: HANDLE,
    root_pid: u32,
    graceful_stop: Option<GracefulStop>,
    stop_timeout: Duration,
}

struct GracefulStop {
    command: String,
    args: Vec<String>,
    workdir: Option<String>,
}

unsafe impl Send for JobObject {}

impl PlatformAdapter for WindowsAdapter {
    fn prepare_command(
        &self,
        command: &mut Command,
        config: &ToolConfig,
        stop_timeout: Duration,
    ) -> Result<Box<dyn ProcessGuard>> {
        if config.admin {
            bail!(
                "admin=true requires the elevated helper, which is outside the first-stage Windows MVP"
            );
        }
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_SUSPENDED);
        Ok(Box::new(JobObject::new(config, stop_timeout)?))
    }

    fn memory_usage(&self, pid: u32) -> Result<u64> {
        let mut process =
            unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if process.is_null() {
            process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        }
        if process.is_null() {
            return Err(std::io::Error::last_os_error()).context("OpenProcess failed");
        }
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
        counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                process,
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                counters.cb,
            )
        };
        unsafe { CloseHandle(process) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("GetProcessMemoryInfo failed");
        }
        Ok(counters.PrivateUsage as u64)
    }

    fn process_tree(&self, root_pid: u32) -> Result<Vec<ProcessInfo>> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context("CreateToolhelp32Snapshot failed");
        }
        let mut processes = Vec::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while has_entry {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|&value| value == 0)
                .unwrap_or(entry.szExeFile.len());
            processes.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..name_len]),
                memory_bytes: None,
            });
            has_entry = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        let mut tree = build_process_tree(root_pid, processes);
        for process in &mut tree {
            process.memory_bytes = self.memory_usage(process.pid).ok();
        }
        Ok(tree)
    }

    fn open_path(&self, path: &Path) -> Result<()> {
        let target = wide(path.as_os_str());
        let verb = wide("open");
        let result = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if result <= 32 {
            bail!("ShellExecuteW failed with code {result}");
        }
        Ok(())
    }
}

impl JobObject {
    fn new(config: &ToolConfig, stop_timeout: Duration) -> Result<Self> {
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("CreateJobObjectW failed");
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe { CloseHandle(handle) };
            return Err(std::io::Error::last_os_error()).context("SetInformationJobObject failed");
        }
        let graceful_stop = config
            .graceful_stop_command
            .as_ref()
            .map(|command| GracefulStop {
                command: command.clone(),
                args: config.graceful_stop_args.clone(),
                workdir: config.workdir.clone(),
            });
        Ok(Self {
            handle,
            root_pid: 0,
            graceful_stop,
            stop_timeout,
        })
    }
}

impl ProcessGuard for JobObject {
    fn attach(&mut self, child: &Child) -> Result<()> {
        let process = child.as_raw_handle() as HANDLE;
        if unsafe { AssignProcessToJobObject(self.handle, process) } == 0 {
            return Err(std::io::Error::last_os_error()).context("AssignProcessToJobObject failed");
        }
        resume_process(child.id())
            .context("failed to resume process after Job Object attachment")?;
        self.root_pid = child.id();
        Ok(())
    }

    fn request_graceful_stop(&self) -> Result<bool> {
        let Some(stop) = &self.graceful_stop else {
            return Ok(false);
        };
        let mut command = Command::new(&stop.command);
        command
            .args(&stop.args)
            .env("WINKEEPER_PID", self.root_pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if let Some(workdir) = &stop.workdir {
            command.current_dir(workdir);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to execute graceful stop command {}", stop.command))?;
        let timeout = self.stop_timeout.min(Duration::from_secs(10));
        let _ = thread::Builder::new()
            .name("graceful-stop-reaper".into())
            .spawn(move || {
                let deadline = Instant::now()
                    .checked_add(timeout)
                    .unwrap_or(Instant::now());
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Ok(None) => {
                            let _ = child.kill();
                            let kill_deadline = Instant::now() + Duration::from_secs(2);
                            while child.try_wait().ok().flatten().is_none()
                                && Instant::now() < kill_deadline
                            {
                                thread::sleep(Duration::from_millis(20));
                            }
                            break;
                        }
                    }
                }
            });
        Ok(true)
    }

    fn is_tree_running(&self) -> Result<bool> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("QueryInformationJobObject failed");
        }
        Ok(accounting.ActiveProcesses > 0)
    }

    fn force_stop(&self) -> Result<()> {
        if unsafe { TerminateJobObject(self.handle, 1) } == 0 {
            return Err(std::io::Error::last_os_error()).context("TerminateJobObject failed");
        }
        Ok(())
    }
}

fn resume_process(pid: u32) -> Result<()> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error())
            .context("CreateToolhelp32Snapshot for threads failed");
    }

    let result = (|| {
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut has_entry = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        let mut resumed = false;
        while has_entry {
            if entry.th32OwnerProcessID == pid {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(std::io::Error::last_os_error()).context("OpenThread failed");
                }
                let previous_count = unsafe { ResumeThread(thread) };
                unsafe { CloseHandle(thread) };
                if previous_count == u32::MAX {
                    return Err(std::io::Error::last_os_error()).context("ResumeThread failed");
                }
                resumed = true;
            }
            has_entry = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        if !resumed {
            bail!("no thread found for suspended process {pid}");
        }
        Ok(())
    })();
    unsafe { CloseHandle(snapshot) };
    result
}

pub fn prepare_shutdown_signals() -> Result<()> {
    Ok(())
}

impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

pub fn paths(config_override: Option<PathBuf>) -> Result<AppPaths> {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .context("APPDATA is not set")?;
    let root = appdata.join("WinKeeper");
    let config_file = config_override.unwrap_or_else(|| root.join("config.toml"));
    Ok(AppPaths {
        config_file,
        log_directory: root.join("logs"),
        state_directory: root,
    })
}

pub fn secure_paths(_paths: &AppPaths) -> Result<()> {
    Ok(())
}

pub fn configure_autostart(enabled: bool, config_file: &Path) -> Result<()> {
    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let value_name = wide("WinKeeper");
    let mut key: HKEY = null_mut();
    let result = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null_mut(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        )
    };
    if result != 0 {
        bail!("failed to open Windows Run registry key: {result}");
    }
    let operation = if enabled {
        let command = format!(
            "\"{}\" --config \"{}\" --autostart",
            std::env::current_exe()?.display(),
            config_file.display()
        );
        let data = wide(command);
        unsafe {
            RegSetValueExW(
                key,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * size_of::<u16>()) as u32,
            )
        }
    } else {
        unsafe { RegDeleteValueW(key, value_name.as_ptr()) }
    };
    unsafe { RegCloseKey(key) };
    if operation != 0 && !(operation == 2 && !enabled) {
        bail!("failed to update Windows Run registry value: {operation}");
    }
    Ok(())
}

pub fn show_error(title: &str, message: &str) {
    let title = wide(title);
    let message = wide(message);
    unsafe {
        MessageBoxW(
            HWND::default(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn process_is_resumed_only_after_job_attachment() {
        let adapter = WindowsAdapter;
        let config = ToolConfig {
            name: "job-attachment-test".into(),
            command: "cmd.exe".into(),
            args: vec!["/C".into(), "exit 0".into()],
            ..ToolConfig::default()
        };
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut guard = adapter
            .prepare_command(&mut command, &config, Duration::from_secs(1))
            .unwrap();
        let mut child = command.spawn().unwrap();

        assert!(child.try_wait().unwrap().is_none());
        guard.attach(&child).unwrap();
        assert!(child.wait().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(2);
        while guard.is_tree_running().unwrap() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!guard.is_tree_running().unwrap());
    }

    #[test]
    fn configured_graceful_stop_hook_is_executed_before_job_termination() {
        let adapter = WindowsAdapter;
        let config = ToolConfig {
            name: "graceful-stop-test".into(),
            command: "cmd.exe".into(),
            args: vec!["/C".into(), "ping -n 30 127.0.0.1 >NUL".into()],
            graceful_stop_command: Some("cmd.exe".into()),
            graceful_stop_args: vec!["/C".into(), "exit 0".into()],
            ..ToolConfig::default()
        };
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut guard = adapter
            .prepare_command(&mut command, &config, Duration::from_secs(1))
            .unwrap();
        let mut child = command.spawn().unwrap();
        guard.attach(&child).unwrap();

        assert!(guard.request_graceful_stop().unwrap());
        guard.force_stop().unwrap();
        let _ = child.wait().unwrap();
    }
}
