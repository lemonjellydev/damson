//! Only the Hub window accepts local connections. A file lock also makes an
//! already running standalone window visible to status, without a listener.
use super::{Ask, Reply, Request, mcp, vault};
use crate::link::ProfileProblem;
use crate::runtime::{Handle, profile, profile_root};
use serde_json::Value;
use std::fs::{self, File};
use std::future::{Future, poll_fn};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc::SyncSender};
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(2);
const STOP: u8 = 1;
pub(in crate::runtime) const TOOLS: u8 = 2;
const STATUS: u8 = 3;
pub(in crate::runtime) const CANCEL: u8 = 4;

pub(super) async fn race<A: Future, B: Future>(a: A, b: B) -> Result<A::Output, B::Output> {
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    poll_fn(|cx| {
        if let Poll::Ready(value) = a.as_mut().poll(cx) {
            return Poll::Ready(Ok(value));
        }
        b.as_mut().poll(cx).map(Err)
    })
    .await
}

fn directory(create: bool) -> io::Result<PathBuf> {
    let root = profile_root().ok_or(ErrorKind::NotFound)?;
    if create {
        fs::create_dir_all(root.parent().ok_or(ErrorKind::NotFound)?)?;
    }
    for path in [&root, &root.join("hub")] {
        if !path.try_exists()? {
            if !create {
                return Err(ErrorKind::NotFound.into());
            }
            let _ = vault::private_directory(path, true);
        }
        vault::private_directory(path, false).map_err(|_| ErrorKind::PermissionDenied)?;
    }
    Ok(root.join("hub"))
}

fn reserve(dir: &Path) -> io::Result<Option<File>> {
    match profile::lock(dir) {
        Ok(lock) => Ok(Some(lock)),
        Err(ProfileProblem::InUse) => Ok(None),
        Err(_) => Err(ErrorKind::PermissionDenied.into()),
    }
}

// Every independently opened window holds a shared lock. The listener
// lock is separate so closing the first window cannot hide the others.
fn registration(dir: &Path) -> io::Result<File> {
    let path = dir.join("windows");
    match File::create_new(&path) {
        Ok(file) => return Ok(file),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    #[cfg(windows)]
    return crate::runtime::win32::read_file(&path);
    #[cfg(unix)]
    {
        if !path.symlink_metadata()?.is_file() {
            return Err(ErrorKind::InvalidData.into());
        }
        File::open(path)
    }
}

fn occupied(dir: &Path) -> io::Result<bool> {
    match registration(dir)?.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use tokio::net::UnixListener;
    pub(super) type Client = tokio::net::UnixStream;
    pub(super) struct Listener(UnixListener);

    pub(super) fn remove(dir: &Path) {
        use std::os::unix::fs::FileTypeExt;
        let path = dir.join("socket");
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            let _ = fs::remove_file(path);
        }
    }

    impl Listener {
        pub(super) fn bind(dir: &Path) -> io::Result<Self> {
            remove(dir);
            Ok(Self(UnixListener::bind(dir.join("socket"))?))
        }

        pub(super) async fn accept(&mut self) -> io::Result<Client> {
            Ok(self.0.accept().await?.0)
        }
    }

    pub(super) async fn connect(dir: &Path) -> io::Result<Client> {
        Client::connect(dir.join("socket")).await
    }
}

#[cfg(windows)]
mod pipe_security;

#[cfg(windows)]
mod local {
    use super::*;
    use std::io::{Read, Write};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    pub(super) type Client = tokio::net::windows::named_pipe::NamedPipeClient;
    pub(super) struct Listener {
        name: String,
        pipe: NamedPipeServer,
    }

    fn name(bytes: &[u8; 16]) -> String {
        format!(r"\\.\pipe\damson-{}", vault::hex(bytes))
    }

    pub(super) fn pipe(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        pipe_security::create(&options, name)
    }

    pub(super) fn remove(dir: &Path) {
        let _ = fs::remove_file(dir.join("endpoint"));
    }

    impl Listener {
        pub(super) fn bind(dir: &Path) -> io::Result<Self> {
            let random = vault::random::<16>().map_err(|_| ErrorKind::Other)?;
            let name = name(&random);
            let pipe = pipe(&name, true)?;
            remove(dir);
            File::create_new(dir.join("endpoint"))?.write_all(&random)?;
            Ok(Self { name, pipe })
        }

        pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            self.pipe.connect().await?;
            let next = pipe(&self.name, false)?;
            Ok(std::mem::replace(&mut self.pipe, next))
        }
    }

    pub(super) async fn connect(dir: &Path) -> io::Result<Client> {
        let mut bytes = [0; 16];
        crate::runtime::win32::read_file(&dir.join("endpoint"))?.read_exact(&mut bytes)?;
        let client = ClientOptions::new().open(name(&bytes))?;
        pipe_security::verify_owner(&client)?;
        Ok(client)
    }
}

pub(crate) struct Instance {
    runtime: Option<tokio::runtime::Runtime>,
    dir: PathBuf,
    _owner: Option<File>,
    _window: File,
}

impl Instance {
    pub(crate) fn claim() -> io::Result<Option<Self>> {
        Self::claim_at(directory(true)?, managed())
    }

    fn claim_at(dir: PathBuf, managed: bool) -> io::Result<Option<Self>> {
        // Status briefly takes the registration lock exclusively, and stop
        // checks the listener lock. Neither probe owns a running window.
        for attempt in 0..=10 {
            if attempt != 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            let owner = if managed {
                let Some(lock) = reserve(&dir)? else {
                    continue;
                };
                if occupied(&dir)? {
                    continue;
                }
                Some(lock)
            } else {
                None
            };
            let window = registration(&dir)?;
            match window.try_lock_shared() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
            return Ok(Some(Self {
                runtime: None,
                dir,
                _owner: owner,
                _window: window,
            }));
        }
        Ok(None)
    }

    pub(crate) fn listen(&mut self, core: &Handle) -> io::Result<()> {
        if !managed() {
            return Ok(());
        }
        let pool = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let mut listener = {
            let _enter = pool.enter();
            local::Listener::bind(&self.dir)?
        };
        let queue = core.commands.clone();
        let authority = core.authority.clone();
        pool.spawn(async move {
            let slots = Arc::new(tokio::sync::Semaphore::new(8));
            loop {
                // A temporary resource shortage must not disable the listener
                // until the user restarts the entire desktop.
                let stream = match listener.accept().await {
                    Ok(stream) => stream,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let tx = queue.clone();
                let authority = authority.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    let _ = serve(stream, tx, authority).await;
                });
            }
        });
        self.runtime = Some(pool);
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(WAIT);
            local::remove(&self.dir);
        }
    }
}

pub(in crate::runtime) async fn read_packet(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<Value> {
    let len = stream.read_u32().await? as usize;
    if !(1..=mcp::LINE_LIMIT).contains(&len) {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| ErrorKind::InvalidData.into())
}

pub(in crate::runtime) async fn write_packet(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &Value,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > mcp::LINE_LIMIT {
        return Err(ErrorKind::InvalidData.into());
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

pub(in crate::runtime) async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    tx: SyncSender<Ask>,
    authority: super::Authority,
) -> io::Result<()> {
    let kind = timeout(WAIT, stream.read_u8()).await??;
    match kind {
        STATUS => return stream.write_u8(STATUS).await,
        STOP => {
            slint::invoke_from_event_loop(|| crate::with_app(crate::App::quit))
                .map_err(|_| ErrorKind::BrokenPipe)?;
            return stream.write_u8(STOP).await;
        }
        TOOLS => {}
        _ => return Err(ErrorKind::InvalidData.into()),
    }
    let connection = Arc::new(());
    loop {
        // Idle sessions wait for the next command without polling or a timer.
        match stream.read_u8().await? {
            TOOLS => {}
            // A cancellation can cross a response already in transit.
            CANCEL => continue,
            _ => return Err(ErrorKind::InvalidData.into()),
        }
        let params = timeout(WAIT, read_packet(&mut stream)).await??;
        let tool = mcp::tool(&params).ok_or(ErrorKind::InvalidData)?;
        let authorization = authority.snapshot();
        let (request, answer) = Request::new(&connection, authorization.clone(), tool);
        let reply = if tx.try_send(Ask::Hub(request)).is_ok() {
            // EOF, cancellation or a second outstanding command withdraws the first.
            match race(stream.read_u8(), timeout(super::APPROVAL_TIME, answer)).await {
                Ok(Ok(CANCEL)) => Reply::Denied,
                Ok(_) => return Ok(()),
                Err(Ok(Ok(Reply::Read(_, _)))) if authorization.strong_count() == 0 => {
                    Reply::Denied
                }
                Err(Ok(Ok(reply))) => reply,
                Err(_) if params["name"] == "send" => Reply::Unconfirmed,
                Err(_) => Reply::Denied,
            }
        } else {
            Reply::Denied
        };
        timeout(WAIT, write_packet(&mut stream, &mcp::result(reply))).await??;
    }
}

async fn connect(kind: u8) -> io::Result<local::Client> {
    let dir = directory(false)?;
    if !occupied(&dir)? {
        return Err(ErrorKind::NotConnected.into());
    }
    let mut stream = local::connect(&dir).await?;
    stream.write_u8(kind).await?;
    Ok(stream)
}

pub(super) async fn call(
    bridge: &mut Option<local::Client>,
    params: &Value,
    cancel: tokio::sync::oneshot::Receiver<()>,
) -> Value {
    let mut submitted = false;
    let exchange = async {
        if bridge.is_none() {
            if params["name"] != "link" {
                return Err(io::Error::from(ErrorKind::PermissionDenied));
            }
            *bridge = Some(timeout(WAIT, connect(TOOLS)).await??);
        }
        let stream = bridge.as_mut().ok_or(ErrorKind::NotConnected)?;
        stream.write_u8(TOOLS).await?;
        submitted = true;
        write_packet(stream, params).await?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut reply = std::pin::pin!(read_packet(&mut reader));
        match race(cancel, reply.as_mut()).await {
            Err(value) => value,
            Ok(_) => {
                writer.write_u8(CANCEL).await?;
                reply.await
            }
        }
    };
    if let Ok(Ok(reply)) = timeout(super::APPROVAL_TIME + WAIT, exchange).await {
        return reply;
    }
    *bridge = None;
    mcp::result(if submitted && params["name"] == "send" {
        Reply::Unconfirmed
    } else {
        Reply::Denied
    })
}

fn running() -> io::Result<bool> {
    match directory(false) {
        Ok(dir) => occupied(&dir),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// The last independent window can outlive the one started by AgentHub.
// Only the managed window holds the directory lock.
fn listener_running(dir: &Path) -> io::Result<bool> {
    Ok(reserve(dir)?.is_none())
}

async fn control(kind: u8) -> io::Result<()> {
    let mut stream = connect(kind).await?;
    if stream.read_u8().await? != kind {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub(crate) fn managed() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|s| s == "--agenthub-start")
}

fn execute(flag: &str) -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        match flag {
            "--agenthub-mcp" => mcp::stdio().await,
            "--agenthub-status" => {
                let running = running()?;
                let ready = running && matches!(timeout(WAIT, control(STATUS)).await, Ok(Ok(())));
                println!("{}", serde_json::json!({"running":running,"ready":ready}));
                Ok(())
            }
            "--agenthub-stop" => {
                if running()? {
                    let dir = directory(false)?;
                    if !listener_running(&dir)? {
                        return Ok(());
                    }
                    timeout(WAIT, control(STOP)).await??;
                    timeout(Duration::from_secs(8), async {
                        while listener_running(&dir)? {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        Ok::<_, io::Error>(())
                    })
                    .await??;
                }
                Ok(())
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    })
}

/// Handle subprocess commands before creating windows, decoders or profiles.
pub(crate) fn command() {
    if let Some(arg) = std::env::args_os().nth(1)
        && let Some(flag) = arg.to_str()
        && flag.starts_with("--agenthub-")
        && !managed()
    {
        std::process::exit(i32::from(execute(flag).is_err()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::AgentCommand;
    use crate::runtime::agenthub::Authority;

    #[test]
    fn a_standalone_window_does_not_keep_the_listener_running() {
        let dir = std::env::temp_dir().join(vault::hex(&vault::random::<16>().unwrap()));
        vault::private_directory(&dir, true).unwrap();
        let owner = reserve(&dir).unwrap().unwrap();
        let window = registration(&dir).unwrap();
        window.try_lock_shared().unwrap();
        assert!(listener_running(&dir).unwrap());
        drop(owner);
        assert!(occupied(&dir).unwrap());
        assert!(!listener_running(&dir).unwrap());
        drop(window);
        assert!(!occupied(&dir).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_accepts_consecutive_status_requests_without_opening_a_profile() {
        let dir = std::env::temp_dir().join(vault::hex(&vault::random::<16>().unwrap()));
        vault::private_directory(&dir, true).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                timeout(WAIT, async {
                    let mut listener = local::Listener::bind(&dir).unwrap();
                    let (tx, rx) = std::sync::mpsc::sync_channel(2);
                    for _ in 0..2 {
                        let mut client = local::connect(&dir).await.unwrap();
                        let server = listener.accept().await.unwrap();
                        client.write_u8(STATUS).await.unwrap();
                        let job = tokio::spawn(serve(server, tx.clone(), Authority::default()));
                        assert_eq!(client.read_u8().await.unwrap(), STATUS);
                        job.await.unwrap().unwrap();
                    }
                    assert!(rx.try_recv().is_err());
                })
                .await
                .unwrap();
            });
        local::remove(&dir);
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn managed_start_retries_short_status_and_stop_locks() {
        let dir = std::env::temp_dir().join(vault::hex(&vault::random::<16>().unwrap()));
        vault::private_directory(&dir, true).unwrap();
        for status in [true, false] {
            let probe = if status {
                let file = registration(&dir).unwrap();
                file.try_lock().unwrap();
                file
            } else {
                reserve(&dir).unwrap().unwrap()
            };
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                drop(probe);
            });
            let window = Instance::claim_at(dir.clone(), true).unwrap();
            release.join().unwrap();
            assert!(window.is_some());
            assert!(listener_running(&dir).unwrap());
            assert!(occupied(&dir).unwrap());
            drop(window);
        }
        let other = Instance::claim_at(dir.clone(), false).unwrap().unwrap();
        assert!(Instance::claim_at(dir.clone(), true).unwrap().is_none());
        drop(other);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn held_controls_block_requests_until_the_last_retry() {
        let auth = Authority::default();
        let lower = Ask::Agent(AgentCommand::Disconnect { session: 8 });
        let old = auth.snapshot();
        auth.hold(&lower);
        auth.hold(&Ask::Shutdown);
        assert!(old.upgrade().is_none());
        assert!(auth.submit(lower.clone(), |_| Err(())).is_err());
        assert!(auth.snapshot().upgrade().is_none());
        auth.submit(lower, |_| Ok(())).unwrap();
        assert!(auth.snapshot().upgrade().is_none());
        auth.submit(Ask::Shutdown, |_| Ok(())).unwrap();
        assert!(old.upgrade().is_none());
    }

    #[test]
    fn cancelling_one_request_preserves_the_connection() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                timeout(WAIT, async {
                    let (mut client, server) = tokio::io::duplex(8192);
                    let (tx, rx) = std::sync::mpsc::sync_channel(2);
                    let job = tokio::spawn(serve(server, tx, Authority::default()));
                    client.write_u8(TOOLS).await.unwrap();
                    client.write_u8(TOOLS).await.unwrap();
                    write_packet(&mut client, &serde_json::json!({"name":"link"}))
                        .await
                        .unwrap();
                    client.write_u8(CANCEL).await.unwrap();
                    let declined = read_packet(&mut client).await.unwrap();
                    assert!(declined["isError"] == true);
                    let Ask::Hub(first) = rx.try_recv().unwrap() else {
                        panic!()
                    };
                    assert!(!first.live());
                    client.write_u8(TOOLS).await.unwrap();
                    write_packet(&mut client, &serde_json::json!({"name":"link"}))
                        .await
                        .unwrap();
                    tokio::task::yield_now().await;
                    let Ask::Hub(second) = rx.try_recv().unwrap() else {
                        panic!()
                    };
                    assert!(second.live());
                    second.answer(Reply::Code("comparison".into()));
                    assert!(read_packet(&mut client).await.unwrap()["isError"] == false);
                    drop(client);
                    let _ = job.await.unwrap();
                })
                .await
                .unwrap()
            });
    }
}
