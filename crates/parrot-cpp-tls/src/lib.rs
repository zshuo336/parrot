// SPDX-License-Identifier: AGPL-3.0-only
//! Private transport for the POSIX C++ lite ABI. One worker owns each TLS session.
#![cfg(unix)]
mod durable_ffi;
mod inbox;
mod outbox;
use parrot_remote::handshake::TopologyRole;
use parrot_remote::tls::{client_connector, verify_node_identity, verify_node_role, TlsConfig};
use rustls_pki_types::ServerName;
use std::{
    ffi::{c_char, CStr, OsStr},
    net::TcpStream,
    os::{
        fd::{BorrowedFd, IntoRawFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    thread,
};
use tokio::sync::oneshot;

pub struct Bridge {
    stop: oneshot::Sender<()>,
    worker: thread::JoinHandle<()>,
    roles: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

pub struct Credentials {
    connector: tokio_rustls::TlsConnector,
    name: String,
    server_name: ServerName<'static>,
}

// A C host can retain the default SIGPIPE disposition. A vectored TLS write
// racing shutdown must deliver EPIPE to this worker without signalling its host.
fn block_worker_sigpipe() -> std::io::Result<()> {
    unsafe {
        let mut set = std::mem::MaybeUninit::uninit();
        if libc::sigemptyset(set.as_mut_ptr()) != 0
            || libc::sigaddset(set.as_mut_ptr(), libc::SIGPIPE) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut());
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }
}

/// # Safety
/// Both inputs are NUL-terminated. Free a successful result with pl_tls_free.
#[no_mangle]
pub unsafe extern "C" fn pl_tls_prepare(
    directory: *const c_char,
    peer: *const c_char,
) -> *mut Credentials {
    if directory.is_null() || peer.is_null() {
        return std::ptr::null_mut();
    }
    let prepare = || -> Result<_, Box<dyn std::error::Error>> {
        let path = Path::new(OsStr::from_bytes(CStr::from_ptr(directory).to_bytes()));
        let name = CStr::from_ptr(peer).to_str()?.to_owned();
        let server_name = ServerName::try_from(name.clone())?;
        let config = TlsConfig::from_file_paths(
            &path.join("cert.pem"),
            &path.join("key.pem"),
            &path.join("ca.pem"),
        )?;
        let connector = client_connector(&config)?;
        Ok(Box::into_raw(Box::new(Credentials {
            connector,
            name,
            server_name,
        })))
    };
    std::panic::catch_unwind(prepare)
        .ok()
        .and_then(Result::ok)
        .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// The pointer must come from pl_tls_prepare and may be freed once.
#[no_mangle]
pub unsafe extern "C" fn pl_tls_free(config: *mut Credentials) {
    if !config.is_null() {
        drop(Box::from_raw(config));
    }
}

/// # Safety
/// Supply live credentials, a connected nonblocking fd, and valid output slots.
/// On success the caller owns the local fd and the bridge handle.
#[no_mangle]
pub unsafe extern "C" fn pl_tls_start(
    fd: i32,
    config: *const Credentials,
    local_fd: *mut i32,
    handle: *mut *mut Bridge,
) -> i32 {
    if config.is_null() || local_fd.is_null() || handle.is_null() || fd < 0 {
        return -1;
    }
    let start = || -> Result<_, Box<dyn std::error::Error>> {
        let config = &*config;
        let connector = config.connector.clone();
        let name = config.name.clone();
        let server_name = config.server_name.clone();
        let tcp = TcpStream::from(BorrowedFd::borrow_raw(fd).try_clone_to_owned()?);
        let (local, remote) = UnixStream::pair()?;
        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            use std::os::fd::AsRawFd;
            let on: libc::c_int = 1;
            for socket in [tcp.as_raw_fd(), local.as_raw_fd(), remote.as_raw_fd()] {
                if libc::setsockopt(
                    socket,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&on as *const libc::c_int).cast(),
                    std::mem::size_of_val(&on) as libc::socklen_t,
                ) != 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
        }
        local.set_nonblocking(true)?;
        remote.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        let (stop, cancelled) = oneshot::channel();
        let roles = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let verified = roles.clone();
        let worker = thread::Builder::new()
            .name("parrot-lite-tls".into())
            .spawn(move || {
                if block_worker_sigpipe().is_err() {
                    return;
                }
                runtime.block_on(async move {
                    let transfer = async {
                        let tcp = tokio::net::TcpStream::from_std(tcp)?;
                        let mut pipe = tokio::net::UnixStream::from_std(remote)?;
                        let mut tls = connector.connect(server_name, tcp).await?;
                        let certs = tls.get_ref().1.peer_certificates().unwrap_or_default();
                        verify_node_identity(certs, &name).map_err(std::io::Error::other)?;
                        let mut mask = 1;
                        for role in [
                            TopologyRole::Hub,
                            TopologyRole::Border,
                            TopologyRole::Directory,
                        ] {
                            if verify_node_role(certs, &name, role).is_ok() {
                                mask |= 1 << role as u8;
                            }
                        }
                        verified.store(mask, std::sync::atomic::Ordering::Release);
                        tokio::io::copy_bidirectional(&mut pipe, &mut tls).await
                    };
                    tokio::select! { biased; _ = cancelled => (), _ = transfer => () }
                });
            })?;
        Ok((
            local,
            Bridge {
                stop,
                worker,
                roles,
            },
        ))
    };
    // Credentials are only borrowed for cloning; neither output is published until success.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(start)) {
        Ok(Ok((local, bridge))) => {
            *local_fd = local.into_raw_fd();
            *handle = Box::into_raw(Box::new(bridge));
            0
        }
        _ => -1,
    }
}

/// # Safety
/// The handle must be live and owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn pl_tls_permits_role(handle: *const Bridge, role: u8) -> bool {
    role <= 3
        && !handle.is_null()
        && (*handle).roles.load(std::sync::atomic::Ordering::Acquire) & (1 << role) != 0
}

/// # Safety
/// Pass a live handle returned by pl_tls_start exactly once.
#[no_mangle]
pub unsafe extern "C" fn pl_tls_stop(handle: *mut Bridge) {
    if !handle.is_null() {
        let Bridge { stop, worker, .. } = *Box::from_raw(handle);
        let _ = stop.send(());
        let _ = worker.join();
    }
}
