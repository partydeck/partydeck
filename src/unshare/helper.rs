use std::{
    ffi::OsStr,
    fs::{self, File},
    io::Write,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    process::Command,
    time::Duration,
};

use anyhow::Context;
use nix::{
    cmsg_space,
    errno::Errno,
    libc::{self},
    mount::{MntFlags, MsFlags, mount, umount2},
    sys::{
        signal,
        socket::{ControlMessage, ControlMessageOwned, recvmsg, sendmsg},
    },
    unistd::unlink,
};
use serde::{Deserialize, Serialize};

pub const NONE_STR: Option<&OsStr> = None::<&OsStr>;

pub struct ReverseDropVec<T>(pub Vec<T>);
impl<T> Drop for ReverseDropVec<T> {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RpcMessage {
    Closed,
    Started {
        pid: u32,
        stdin: Option<usize>,
        stdout: Option<usize>,
        stderr: Option<usize>,
        namespace_user_file: usize,
    },
    LaunchFailed,

    Mount(MountType),
    Unmount(PathBuf),
}

#[repr(transparent)]
pub struct AutoDieChild(pub std::process::Child);
impl Drop for AutoDieChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

pub struct RpcSocket {
    pub stream: UnixStream,
}

impl RpcSocket {
    pub fn new(stream: OwnedFd) -> Self {
        let stream = UnixStream::from(stream);
        stream
            .set_write_timeout(Some(Duration::from_millis(5000)))
            .unwrap(); // Unwrap should never be hit
        stream
            .set_read_timeout(Some(Duration::from_millis(5000)))
            .unwrap(); // Unwrap should never be hit
        RpcSocket { stream }
    }

    // Send message with a Vec of FDs
    pub fn send_message_with_fds(
        &mut self,
        msg: RpcMessage,
        fds: Vec<OwnedFd>,
    ) -> anyhow::Result<()> {
        let mut buf = Vec::new();
        postcard::to_io(&msg, &mut buf).context("Failed to encode unshare request message")?;

        let raw_fds: Vec<RawFd> = fds.iter().map(|f| f.as_raw_fd()).collect();

        let cmsg = if !raw_fds.is_empty() {
            vec![ControlMessage::ScmRights(&raw_fds)]
        } else {
            vec![]
        };

        let iov = [std::io::IoSlice::new(&buf)];
        match sendmsg::<()>(
            self.stream.as_raw_fd(),
            &iov,
            &cmsg,
            nix::sys::socket::MsgFlags::empty(),
            None,
        ) {
            Ok(_) => Ok(()),
            Err(Errno::EPIPE) => Ok(()), // Ignore pipe closed errors, communication dead, but we really dont care.
            Err(e) => Err(e).context("Failed to send message with FDs"),
        }?;

        std::mem::forget(fds); // Don't close the FDs; ownership transferred
        Ok(())
    }

    // Receive message and automatically collect all FDs from control messages
    pub fn recv_message_with_fds(&mut self) -> anyhow::Result<(RpcMessage, Vec<OwnedFd>)> {
        let mut buf = [0u8; 2048];
        let mut cmsg_buf = cmsg_space!([RawFd; 16]); // Space for up to 16 FDs

        let mut iov = [std::io::IoSliceMut::new(&mut buf)];

         
        let msg_with_err = recvmsg::<()>(
            self.stream.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg_buf),
            nix::sys::socket::MsgFlags::empty(),
        );

        let msg = match msg_with_err {
            Ok(msg) => msg,
            Err(Errno::EAGAIN) => anyhow::bail!("Receiving took too long, most likely means container is stuck while starting."),
            e => e.context("Failed to receive message from socket")?
        };

        let msg_size = msg.bytes;

        // Collect all FDs from all control messages
        let mut fds = Vec::new();

        for cmsg in msg.cmsgs().context("Failed to get fds sent over unshare socket")? {
            if let ControlMessageOwned::ScmRights(raw_fds) = cmsg {
                for raw_fd in raw_fds {
                    fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                }
            }
        }

        if msg_size == 0 {
            // Other side closed fd / EPIPE producing on write now.
            return Ok((RpcMessage::Closed, fds));
        }

        let msg_data = postcard::from_bytes::<RpcMessage>(&buf[..msg_size]).context("Failed to decode unshare message buffer.")?;

        Ok((msg_data, fds))
    }

    pub fn send_message(&mut self, msg: RpcMessage) -> anyhow::Result<()> {
        self.send_message_with_fds(msg, Vec::new())
    }

    pub fn recv_message(&mut self) -> anyhow::Result<RpcMessage> {
        Ok(self.recv_message_with_fds()?.0)
    }
}
impl Drop for RpcSocket {
    fn drop(&mut self) {
        let _ = self.send_message(RpcMessage::Closed);
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
    }
}

pub struct PidFD {
    fd: OwnedFd,
    last_exit_code: Option<i32>,
}

impl PidFD {
    pub fn open(pid: u32) -> anyhow::Result<Self> {
        unsafe {
            // Please note, nix has nothing for pidfd for whatever reason, I had to clone from cmd.spawn() [process.spawn] and they just use libc too lol.
            // Race condition here may be possible before pidfd creation, but because we never called `wait`, kernel should make sure the PID is still valid here.
            let pidfd_raw = cvt_libc_err(libc::syscall(libc::SYS_pidfd_open, pid, 0))
                .context("Failed to open pidfd")?;

            Ok(Self {
                fd: OwnedFd::from_raw_fd(pidfd_raw as RawFd),
                last_exit_code: None,
            })
        }
    }

    pub fn open_from_fd(fd: &OwnedFd) -> anyhow::Result<Self> {
        Ok(Self {
            fd: fd.try_clone().context("Trying to open PIDFD from raw FD")?,
            last_exit_code: None,
        })
    }

    pub fn signal(&mut self, signal: signal::Signal) -> anyhow::Result<()> {
        cvt_libc_err(unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd() as u32,
                signal,
                core::ptr::null::<()>(),
                0,
            )
        })
        .context("Failed to send signal to pidfd")
        .map(std::mem::drop)
    }

    // Note new kernels only. 6.15+ as said from stdlib, but this is handled safely in wait_inner
    fn recover_reaped_exit_code(&mut self) -> anyhow::Result<i32> {
        let mut pidfd_info: libc::pidfd_info = unsafe { core::mem::zeroed() };
        pidfd_info.mask = libc::PIDFD_INFO_EXIT as u64;
        cvt_libc_err(unsafe {
            libc::ioctl(self.fd.as_raw_fd(), libc::PIDFD_GET_INFO, &mut pidfd_info).into()
        })
        .context("Failed to recover exit code from pidfd")?;

        self.last_exit_code = Some(pidfd_info.exit_code);
        Ok(pidfd_info.exit_code)
    }

    pub fn wait(&mut self) -> anyhow::Result<Option<i32>> {
        self.wait_inner(false)
    }

    pub fn try_wait(&mut self) -> anyhow::Result<Option<i32>> {
        self.wait_inner(true)
    }

    fn wait_inner(&mut self, nonblocking: bool) -> anyhow::Result<Option<i32>> {
        // TODO WARNING THIS IS USING NEW LINUX KERNEL CALL AS A REQUIREMENT. SHOULD INSTEAD CALL TO THE IPC TO GET THIS INFO FROM REAL CHILD TO CHECK IF DEAD.
        if self.last_exit_code.is_some() {
            return Ok(self.last_exit_code);
        }

        // Poll the pidfd for readability (indicates process has exited)
        let mut pollfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };

        let timeout = if nonblocking { 0 } else { -1 };
        let poll_result = unsafe { libc::poll(&mut pollfd, 1, timeout) };

        match cvt_libc_err(poll_result as i64) {
            Err(e) => return Err(anyhow::Error::from(e)),
            Ok(0) => {
                // Timeout (only in nonblocking mode)
                return Ok(None);
            }
            Ok(_) => {} // pidfd is readable, process exited
        }

        // Process has exited; try to get exit code
        match self.recover_reaped_exit_code() {
            Ok(exit_code) => {
                self.last_exit_code = Some(exit_code);
                Ok(self.last_exit_code)
            }
            Err(e) => {
                // Fallback: on older kernels, we can't recover exit code
                // but we know the process exited
                eprintln!("Warning: could not recover exit code: {}", e);
                self.last_exit_code = Some(0);
                Ok(self.last_exit_code)
            }
        }
    }

    fn from_waitid_siginfo(siginfo: libc::siginfo_t) -> i32 {
        let status = unsafe { siginfo.si_status() };

        match siginfo.si_code {
            libc::CLD_EXITED => (status & 0xff) << 8,
            libc::CLD_KILLED => status,
            libc::CLD_DUMPED => status | 0x80,
            libc::CLD_CONTINUED => 0xffff,
            libc::CLD_STOPPED | libc::CLD_TRAPPED => ((status & 0xff) << 8) | 0x7f,
            _ => unreachable!("waitid() should only return the above codes"),
        }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn as_owned(&self) -> Result<OwnedFd, std::io::Error> {
        self.fd.try_clone()
    }
}

// Copied below from rust stdlib, because they are not public (For some reason) and I didnt want to std::transmute.

pub fn cvt_libc_err(t: i64) -> std::io::Result<i64> {
    if t == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(t)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MountOverlayType {
    Temp,
    Host(PathBuf),
    Container(PathBuf),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MountType {
    // to use kernel overlayfs system, you must specify a work dir on the same file system as your base.
    Overlay {
        target: PathBuf,
        upper: MountOverlayType,
        lower_dirs: Vec<MountOverlayType>,
        work_temp_dir: MountOverlayType,
    },

    Bind {
        target: PathBuf,
        source: PathBuf,
        source_inside: bool,
    }, // maybe replace with MountOverlayType.
    Temp {
        target: PathBuf,
    },

    MkDir {
        target: PathBuf,
        fail_if_exists: bool,
    },
    MkFile {
        target: PathBuf,
        fail_if_exists: bool,
    }, // Will only write if file not exists
    WriteFile {
        target: PathBuf,
        data: String,
        overwrite: bool,
        fail_if_exists: bool,
    },

    Unmount {
        target: PathBuf,
        fail: bool,
    },
    Unlink {
        target: PathBuf,
        fail: bool,
    },
}

pub enum UnmountReference {
    Unmount { target: PathBuf },
    Unlink { target: PathBuf },
    KillProcess { target: AutoDieChild },
}
impl Drop for UnmountReference {
    fn drop(&mut self) {
        match self {
            UnmountReference::Unmount { target } => {
                if target.exists() {
                    let _ = umount2(target, MntFlags::MNT_DETACH | MntFlags::MNT_FORCE);
                }
            }
            UnmountReference::Unlink { target } => {
                let _ = unlink(target); // I really dont care, this can fail, doesnt affect much.
            }
            UnmountReference::KillProcess { target: _ } => {}
        }
        // todo!()
    }
}

impl MountType {
    pub fn execute(&self) -> anyhow::Result<Vec<UnmountReference>> {
        self.inner_execute()
            .with_context(|| format!("While processing mount: {:?}", self))
    }
    fn inner_execute(&self) -> anyhow::Result<Vec<UnmountReference>> {
        let mut response_mount = vec![];
        match self {
            MountType::Overlay {
                target,
                upper,
                lower_dirs,
                work_temp_dir,
            } => {
                let base_unshare = PathBuf::from("/tmp/PARTYDECK_TEMP_UNSHARE/");

                // Always using temp dir we create. Avoids issues with overlay work dir not being in the correct place.
                // Also fixes issues with fuse-overlayfs loopback problems.
                // Only problem is that IF we use this, kernel overlayfs WILL NOT WORK. It knows the real file system before the bind mount.
                // and will as a result fail to mount with the work directory error.
                // to use kernel overlayfs system, you must specify a work dir on the same file system as your base.

                let work_temp_dir_safe =
                    base_unshare.join(format!("overlay_work-{}", fastrand::u64(..)));
                fs::create_dir_all(&work_temp_dir_safe).with_context(||format!("Failed to create work dir: {:?}", work_temp_dir_safe))?;
                response_mount.extend(match work_temp_dir.clone() {
                    MountOverlayType::Temp => vec![], // If used, kernel overlay WILL fail. fuse should work as a fallback here. Left for that reason.

                    // Eventually this should be fixed to work, for now this doesnt, bind mount counts as a distinct mount point? Not sure.
                    MountOverlayType::Host(source) => MountType::Bind {
                        target: work_temp_dir_safe.clone(),
                        source,
                        source_inside: false,
                    }
                    .execute()?,
                    MountOverlayType::Container(source) => MountType::Bind {
                        target: work_temp_dir_safe.clone(),
                        source,
                        source_inside: true,
                    }
                    .execute()?,
                });

                let overlay_intermediate_dir =
                    base_unshare.join(format!("overlay_intermediate-{}", fastrand::u64(..)));
                fs::create_dir_all(&overlay_intermediate_dir)?;

                let mut lower_dirs = lower_dirs.clone();
                // Add a default if no provided
                if lower_dirs.len() == 0 {
                    lower_dirs.push(MountOverlayType::Temp);
                }

                let mut lowers_safe = vec![];
                for lower in lower_dirs {
                    let safe_path_created =
                        base_unshare.join(format!("overlay_lower_safe-{}", fastrand::u64(..)));
                    fs::create_dir_all(&safe_path_created).with_context(||format!("Failed to create lower dir: {:?}", safe_path_created))?;
                    response_mount.extend(match lower.clone() {
                        MountOverlayType::Temp => vec![],
                        MountOverlayType::Host(source) => MountType::Bind {
                            target: safe_path_created.clone(),
                            source,
                            source_inside: false,
                        }
                        .execute()?,
                        MountOverlayType::Container(source) => MountType::Bind {
                            target: safe_path_created.clone(),
                            source,
                            source_inside: true,
                        }
                        .execute()?,
                    });
                    lowers_safe.push(safe_path_created);
                }

                let overlays_safe_arg = lowers_safe
                    .iter()
                    .map(|dir| dir.canonicalize().map(|p| p.to_string_lossy().into_owned()))
                    .collect::<std::io::Result<Vec<String>>>().with_context(||format!("Failed to canonicalize lower dirs: {:?}", lowers_safe))?
                    .join(":");

                let upper_safe =
                    base_unshare.join(format!("overlay_upper_safe-{}", fastrand::u64(..)));
                fs::create_dir_all(&upper_safe).with_context(||format!("Failed to create upper dir: {:?}", upper_safe))?;
                response_mount.extend(match upper.clone() {
                    MountOverlayType::Temp => vec![],
                    MountOverlayType::Host(source) => MountType::Bind {
                        target: upper_safe.clone(),
                        source,
                        source_inside: false,
                    }
                    .execute()?,
                    MountOverlayType::Container(source) => MountType::Bind {
                        target: upper_safe.clone(),
                        source,
                        source_inside: true,
                    }
                    .execute()?,
                });

                let opts = format!(
                    "lowerdir={},upperdir={},workdir={},userxattr",
                    overlays_safe_arg,
                    upper_safe.canonicalize().with_context(||format!("Failed to canonicalize upper dir: {:?}", upper_safe))?.to_string_lossy(),
                    work_temp_dir_safe.canonicalize().with_context(||format!("Failed to canonicalize work dir: {:?}", work_temp_dir_safe))?.to_string_lossy(),
                );

                // Mount works, but only if we dont have circular reference.

                if let Err(mnt_err) = mount(
                    NONE_STR,
                    &overlay_intermediate_dir,
                    Some("overlay"),
                    MsFlags::empty(),
                    Some(OsStr::new(&opts)),
                )
                .context(format!(
                    "Failed to bind overlayfs {:?} - {}",
                    overlay_intermediate_dir, opts
                )) {
                    eprintln!(
                        "Overlay mount direct failed! Trying fallback. - {:#?}",
                        mnt_err
                    );

                    let mut cmd = Command::new("fuse-overlayfs");
                    cmd.args(["-o", &opts]);
                    cmd.arg(&overlay_intermediate_dir);

                    if !cmd.status().context("Getting fuse-overlayfs's status.")?.success() {
                        anyhow::bail!("Fuse overlayfs failed, unknown why. Opts: {}", opts);
                    }
                }
                response_mount.push(UnmountReference::Unmount {
                    target: overlay_intermediate_dir.clone(),
                });

                response_mount.extend(
                    MountType::Bind {
                        target: target.clone(),
                        source: overlay_intermediate_dir,
                        source_inside: true,
                    }
                    .execute()?,
                );
            }
            MountType::Bind {
                target,
                source,
                source_inside: bind_inside_container,
            } => {
                let source = if *bind_inside_container {
                    PathBuf::from(source.canonicalize().with_context(||format!("Failed to canonicalize source dir: {:?}", source))?)
                } else {
                    PathBuf::from("/tmp/PARTYDECK_TEMP_UNSHARE/oldroot")
                        .join(source.canonicalize().with_context(||format!("Failed to canonicalize source dir from outside: {:?}", source))?.strip_prefix("/")?)
                };

                mount(
                    Some(&source),
                    target,
                    NONE_STR,
                    MsFlags::MS_BIND | MsFlags::MS_SILENT,
                    None::<&OsStr>,
                )
                .context(format!("Failed to bind mount device {:?}", target))?;
                response_mount.push(UnmountReference::Unmount {
                    target: target.clone(),
                });
            }
            MountType::Temp { target } => {
                mount(
                    NONE_STR,
                    target,
                    Some("tmpfs"),
                    MsFlags::MS_NOSUID | MsFlags::MS_SILENT,
                    None::<&OsStr>,
                )
                .context(format!("Failed to mount tmpfs on {:?}", target))?;
            }
            MountType::MkDir {
                target,
                fail_if_exists,
            } => {
                if let Err(e) = fs::create_dir_all(target)
                    && *fail_if_exists
                {
                    Err(e)?
                }
            }
            MountType::MkFile {
                target,
                fail_if_exists,
            } => {
                if let Err(e) = File::create_new(target.as_path())
                    && *fail_if_exists
                {
                    Err(e)?
                }
            }
            MountType::WriteFile {
                target,
                data,
                overwrite,
                fail_if_exists,
            } => {
                match if *overwrite {
                    File::create(target)
                } else {
                    File::create_new(target)
                } {
                    Ok(mut file) => {
                        file.write(&data.clone().into_bytes())?;
                        file.flush()?;
                    }
                    Err(e) => {
                        if *fail_if_exists {
                            Err(e)?
                        }
                    }
                }
            }
            MountType::Unmount { target, fail } => {
                if target.exists() {
                    if let Err(e) = umount2(target, MntFlags::MNT_DETACH)
                        .context(format!("Failed to unmount device {:?}", target))
                        .context("Trying to unmount")
                        && *fail
                    {
                        Err(e)?;
                    }
                }
            }
            MountType::Unlink { target, fail } => {
                if let Err(e) = unlink(target).context("Trying to unlink.")
                    && *fail
                {
                    Err(e)?;
                }
            }
        }

        Ok(response_mount)
    }
}
