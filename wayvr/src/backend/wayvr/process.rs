use std::{collections::HashMap, sync::Arc};

use slotmap::new_key_type;
use wayvr_ipc::{packet_client, packet_server};

#[derive(Debug)]
#[allow(dead_code)]
pub struct WayVRProcess {
    pub auth_key: String,
    pub child: std::process::Child,
    pub app_name: String,
    pub exec_path: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub working_dir: Option<String>,
    pub resolution: [u32; 2],
    pub pos_mode: packet_client::PositionMode,
    pub icon: Option<Arc<str>>,

    pub userdata: HashMap<String, String>,
    pub sent_to_desktop: bool,
}

#[derive(Debug)]
pub struct ExternalProcess {
    pub pid: u32,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Process {
    Managed(WayVRProcess),     // Process spawned by WayVR
    External(ExternalProcess), // External process not directly controlled by us
}

#[derive(Clone, Copy)]
pub enum KillSignal {
    Term,
    Kill,
}

impl Process {
    pub fn is_running(&mut self) -> bool {
        match self {
            Self::Managed(p) => p.is_running(),
            Self::External(p) => p.is_running(),
        }
    }

    pub fn kill(&mut self, signal: KillSignal) {
        let signal = match signal {
            KillSignal::Term => libc::SIGTERM,
            KillSignal::Kill => libc::SIGKILL,
        };

        match self {
            Self::Managed(p) => p.kill(signal),
            Self::External(p) => p.kill(signal),
        }
    }

    #[allow(dead_code)]
    pub fn get_name(&self) -> String {
        match self {
            Self::Managed(p) => p
                .get_name()
                .or_else(|| p.exec_path.split('/').next_back().map(String::from))
                .unwrap_or_else(|| String::from("unknown")),
            Self::External(p) => p.get_name().unwrap_or_else(|| String::from("unknown")),
        }
    }

    pub fn to_packet(&self, handle: ProcessHandle) -> packet_server::WvrProcess {
        match self {
            Self::Managed(p) => packet_server::WvrProcess {
                name: p.get_name().unwrap_or_else(|| String::from("unknown")),
                userdata: p.userdata.clone(),
                handle: handle.as_packet(),
            },
            Self::External(p) => packet_server::WvrProcess {
                name: p.get_name().unwrap_or_else(|| String::from("unknown")),
                userdata: HashMap::default(),
                handle: handle.as_packet(),
            },
        }
    }
}

impl Drop for WayVRProcess {
    fn drop(&mut self) {
        if self.is_running() {
            if !self.sent_to_desktop
                && !crate::RESTART.load(std::sync::atomic::Ordering::Relaxed)
            {
                self.relaunch_on_host_desktop();
            }
            log::info!(
                "Sending SIGTERM (graceful exit) to process {} ({})",
                self.child.id(),
                self.exec_path.as_str()
            );
            self.kill(libc::SIGTERM);
        }
    }
}

impl WayVRProcess {
    pub fn relaunch_on_host_desktop(&self) {
        let (real_exec, real_args): (&str, &[String]) =
            if self.exec_path.ends_with("cage") {
                if let Some(pos) = self.args.iter().position(|a| a == "--")
                    && pos + 1 < self.args.len()
                {
                    (&self.args[pos + 1], &self.args[pos + 2..])
                } else if !self.args.is_empty() {
                    (&self.args[0], &self.args[1..])
                } else {
                    (&self.exec_path, &self.args)
                }
            } else {
                (&self.exec_path, &self.args)
            };

        if real_exec.ends_with("xwayland-satellite") {
            return;
        }

        let env_pairs: Vec<(&str, &str)> = self
            .env
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "WAYLAND_DISPLAY" | "DISPLAY" | "WAYVR_AUTH_KEY" | "XDG_SESSION_TYPE"
                )
            })
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let mut cmd = std::process::Command::new("systemd-run");
        cmd.arg("--user").arg("--collect").arg("--quiet");
        if let Some(wd) = &self.working_dir {
            cmd.arg(format!("--working-directory={wd}"));
        }
        for (k, v) in &env_pairs {
            cmd.arg("-E").arg(format!("{k}={v}"));
        }
        cmd.arg("--").arg(real_exec).args(real_args);

        match cmd.spawn() {
            Ok(_) => {
                log::info!("Relaunched {} on host desktop via systemd-run", real_exec);
                return;
            }
            Err(e) => {
                log::warn!("systemd-run failed for host relaunch ({e}); falling back to setsid");
            }
        }

        let mut fallback = std::process::Command::new(real_exec);
        fallback.args(real_args);
        if let Some(wd) = &self.working_dir {
            fallback.current_dir(wd);
        }
        for (k, v) in &env_pairs {
            fallback.env(k, v);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                fallback.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        if let Err(e) = fallback.spawn() {
            log::warn!("Failed to relaunch {real_exec} on host desktop: {e}");
        }
    }

    pub fn send_to_desktop(&mut self) {
        if self.sent_to_desktop {
            return;
        }
        self.sent_to_desktop = true;
        self.relaunch_on_host_desktop();
        self.kill(libc::SIGTERM);
    }
    fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(_exit_status)) => false,
            Ok(None) => true,
            Err(e) => {
                // this shouldn't happen
                log::error!("Child::try_wait failed: {e}");
                false
            }
        }
    }

    fn kill(&mut self, signal: i32) {
        if self.is_running() {
            unsafe {
                // Gracefully stop process
                libc::kill(self.child.id() as i32, signal);
            }
        }
    }

    pub fn get_name(&self) -> Option<String> {
        get_exec_name_from_pid(self.child.id())
    }
}

fn get_exec_name_from_pid(pid: u32) -> Option<String> {
    let path = format!("/proc/{pid}/exe");
    match std::fs::read_link(&path) {
        Ok(buf) => {
            if let Some(process_name) = buf.file_name().and_then(|s| s.to_str()) {
                return Some(String::from(process_name));
            }
            None
        }
        Err(_) => None,
    }
}

impl ExternalProcess {
    fn is_running(&self) -> bool {
        if self.pid == 0 {
            false
        } else {
            std::fs::metadata(format!("/proc/{}", self.pid)).is_ok()
        }
    }

    fn kill(&mut self, signal: i32) {
        if self.pid != 0 {
            unsafe {
                // send SIGINT (^C)
                libc::kill(self.pid as i32, signal);
            }
        }
        self.pid = 0;
    }

    pub fn get_name(&self) -> Option<String> {
        get_exec_name_from_pid(self.pid)
    }
}

new_key_type! {
    pub struct ProcessHandle;
}

impl ProcessHandle {
    pub fn from_packet(handle: packet_server::WvrProcessHandle) -> Self {
        Self::from(slotmap::KeyData::from_ffi(handle.0))
    }

    pub fn as_packet(self) -> packet_server::WvrProcessHandle {
        packet_server::WvrProcessHandle(self.0.as_ffi())
    }
}
