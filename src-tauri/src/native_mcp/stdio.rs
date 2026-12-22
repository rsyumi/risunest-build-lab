//! Desktop stdio transport. Approval and selection belong to the registry. Neither process output nor
//! the configured arguments and environment belong in transport diagnostics.

use super::actor::{Msg, INBOX};
use risunest_ir::{Budget, Charge};
use risunest_services::exchange::ServiceError;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use tokio::sync::mpsc;

pub(super) struct Config {
    pub(super) command: String,
    pub(super) args: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
}

impl Config {
    /// The exact shell:allow-spawn names in capabilities/migrated.json. No paths or shell parsing.
    pub(super) fn allowed(&self) -> bool {
        matches!(self.command.as_str(), "node" | "npm" | "npx" | "docker" | "uvx")
            && self.args.iter().all(|arg| !arg.contains('\0'))
            && self.env.iter().all(|(key, value)| !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0'))
    }
}

type Shutdown = Box<dyn FnOnce() + Send>;

pub(super) struct Child {
    pub(super) stdin: Box<dyn Write + Send>,
    pub(super) stdout: Box<dyn Read + Send>,
    pub(super) stop: Shutdown,
}

pub(super) type Launcher = dyn Fn(&Config) -> io::Result<Child> + Send + Sync;

pub(super) fn spawn(config: &Config) -> io::Result<Child> {
    let mut command = Command::new(&config.command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = command.args(&config.args).envs(&config.env)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let pipes = child.stdin.take().zip(child.stdout.take());
    let stop: Shutdown = Box::new(move || {
        let _ = child.kill();
        let _ = child.wait();
    });
    let Some((stdin, stdout)) = pipes else {
        stop();
        return Err(io::ErrorKind::BrokenPipe.into());
    };
    Ok(Child { stdin: Box::new(stdin), stdout: Box::new(stdout), stop })
}

/// Both the actor and its registry instance can be the first to end. In particular, application exit
/// cannot wait for an aborted async task to be polled again.
#[derive(Clone)]
pub(super) struct Stop(Arc<Mutex<Option<Shutdown>>>);

impl Drop for Stop {
    fn drop(&mut self) {
        let mut stop = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(stop) = stop.take() { stop(); }
    }
}

pub(super) struct Process {
    stop: Stop,
    writes: mpsc::Sender<(u64, Vec<u8>, Charge)>,
}

impl Process {
    pub(super) fn stop_handle(&self) -> Stop { self.stop.clone() }

    pub(super) fn write(&self, write: u64, bytes: Vec<u8>, budget: &Budget) -> Result<(), ServiceError> {
        let charge = budget.reserve_owned(bytes.capacity())?;
        // Waiting here would deadlock a full actor inbox against a full pipe.
        self.writes.try_send((write, bytes, charge)).map_err(|_| ServiceError::Protocol("mcp-stdio-write"))
    }
}

fn deliver(out: &mpsc::WeakSender<Msg>, message: Msg) -> bool {
    out.upgrade().is_some_and(|sender| sender.blocking_send(message).is_ok())
}

pub(super) fn open(config: &Config, launch: &Launcher, out: mpsc::WeakSender<Msg>) -> io::Result<Process> {
    if !config.allowed() { return Err(io::ErrorKind::PermissionDenied.into()); }
    let Child { mut stdin, mut stdout, stop } = launch(config)?;
    let (writes, mut next) = mpsc::channel(INBOX);
    let process = Process { stop: Stop(Arc::new(Mutex::new(Some(stop)))), writes };
    let writer = out.clone();
    thread::Builder::new().name("mcp-stdin".into()).spawn(move || {
        while let Some((write, bytes, charge)) = next.blocking_recv() {
            let failed = stdin.write_all(&bytes).and_then(|_| stdin.flush()).is_err();
            drop(bytes);
            drop(charge);
            if !deliver(&writer, Msg::Written { write, failed }) || failed { break; }
        }
    })?;
    thread::Builder::new().name("mcp-stdout".into()).spawn(move || {
        let mut buffer = [0; 16 * 1024];
        loop {
            let size = match stdout.read(&mut buffer) {
                Ok(size) => size,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            // Only this thread sends EOF, behind every chunk, including an unterminated last line.
            if !deliver(&out, Msg::Stdout(buffer[..size].to_vec())) || size == 0 { break; }
        }
    })?;
    Ok(process)
}
