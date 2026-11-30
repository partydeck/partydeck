use std::{
    ffi::OsStr, fs::{self, File}, io::Write, os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd}, unix::{net::UnixStream, process::CommandExt},
    }, path::PathBuf, process::Command, time::Duration,
};

use anyhow::{Context, bail};
use nix::{
    cmsg_space, errno::Errno, fcntl::{AT_FDCWD, OFlag, openat}, libc::{self, SYS_capset}, mount::{MntFlags, MsFlags, mount, umount2}, poll, sched::{CloneFlags, unshare}, sys::{
        signal,
        socket::{self, ControlMessage, ControlMessageOwned, recvmsg, sendmsg, socketpair},
        stat::{Mode, umask},
    }, unistd::{ForkResult, Pid, chdir, fchdir, fork, mkdir, pivot_root, unlink},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RpcMessage {
    Closed,
    Started {
        pid: u32,
        stdin: Option<usize>,
        stdout: Option<usize>,
        stderr: Option<usize>,
    },
    LaunchFailed,

    Mount(MountType),
    Unmount(PathBuf),
}

#[repr(transparent)]
struct AutoDieChild(std::process::Child);
impl Drop for AutoDieChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

struct RpcSocket {
    stream: UnixStream,
}

impl RpcSocket {
    pub fn new(stream: OwnedFd) -> Self {
        let stream = UnixStream::from(stream);
        stream
            .set_write_timeout(Some(Duration::from_millis(50)))
            .unwrap(); // Unwrap should never be hit
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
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
        postcard::to_io(&msg, &mut buf)?;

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
            Err(Errno::EPIPE) => Ok(()), // Ignore pipe closed errors, COMS are dead, but we really dont care.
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
        let msg = recvmsg::<()>(
            self.stream.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg_buf),
            nix::sys::socket::MsgFlags::empty(),
        ).context("Failed to receive message from socket")?;

        let msg_size = msg.bytes;

        // Collect all FDs from all control messages
        let mut fds = Vec::new();

        for cmsg in msg.cmsgs()? {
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

        let msg_data = postcard::from_bytes::<RpcMessage>(&buf[..msg_size])?;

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


#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MountType {
    // FuseOverlay is a overlay that is mounted outside of the container, where the fuse is closed upon this object being dropped.
    // Both work and target must be on the same block device, so they are specified together here.
    FuseOverlay {target: PathBuf, source: PathBuf, overlay: Option<PathBuf>, work_intermediate_target: Option<(PathBuf, PathBuf)>},
    Overlay {target: PathBuf, source: PathBuf, overlay: Option<PathBuf>},

    Bind {target: PathBuf, source: PathBuf, source_inside: bool},
    Temp {target: PathBuf},

    MkDir {target: PathBuf, fail_if_exists: bool},
    MkFile {target: PathBuf, fail_if_exists: bool}, // Will only write if file not exists
    WriteFile {target: PathBuf, data: String, overwrite: bool, fail_if_exists: bool},

    Unmount {target: PathBuf},
    Unlink {target: PathBuf},
}
impl MountType {
    fn prepare_fuse_overlay(&self) -> anyhow::Result<(Vec<Self>, AutoDieChild)> {
        let Self::FuseOverlay { target, source, overlay, work_intermediate_target  } = self else {bail!("Not a fuse request!")};

        let overlay_dir = if let 
            Some(overlay_dir) = overlay.clone() {
            overlay_dir
        } else {
            let overlay_dir = PathBuf::from(
                "/tmp/PARTYDECK_TEMP_UNSHARE/"
            ).join(format!("overlay-{}",fastrand::u64(..)));

            fs::create_dir_all(&overlay_dir)?;

            overlay_dir
        };

        let (work, intermediate_target) = &if let 
            Some(work_intermediate_target) = work_intermediate_target.clone() {
            work_intermediate_target
        } else {
            let work = PathBuf::from(
                "/tmp/PARTYDECK_TEMP_UNSHARE/"
            ).join(format!("work-{}",fastrand::u64(..)));

            fs::create_dir_all(&work)?;


            let intermediate_target = PathBuf::from(
                "/tmp/PARTYDECK_TEMP_UNSHARE/"
            ).join(format!("intermediate_target-{}",fastrand::u64(..)));

            fs::create_dir_all(&intermediate_target)?;

            (work, intermediate_target)
        };


        for path in [intermediate_target, source, work] {
            let _ = fs::create_dir_all(
                path,
            );
        }


        let opts = format!(
            "lowerdir={},upperdir={},workdir={},userxattr", 
            source.canonicalize().context("Cannonicalizing source")?.to_string_lossy(),
            overlay_dir.canonicalize().context("Cannonicalizing overlay_dir")?.to_string_lossy(),
            work.canonicalize().context("Cannonicalizing work")?.to_string_lossy(),
        );

        let mut cmd = Command::new("fuse-overlayfs");
        cmd.args(["-f", "-o", "auto_unmount", "-o", &opts]);
        cmd.arg(&intermediate_target);


        Ok((
            vec![
                Self::MkDir { target: target.clone(), fail_if_exists: false },
                Self::Bind { target: target.clone(), source: intermediate_target.clone(), source_inside: false },
            ],
            AutoDieChild(cmd.spawn().context("Spawning fuse-overlayfs command")?)
        ))
    }

    pub fn execute(&self) -> anyhow::Result<()> {
        self.inner_execute().with_context(|| format!("While processing mount: {:?}", self))
    }
    fn inner_execute(&self) -> anyhow::Result<()> {
        match self {
            MountType::FuseOverlay {..} => {
                anyhow::bail!("FuseOverlay is not valid directly. Execute and replace before sending.");
            }
            MountType::Overlay {target, source, overlay} => {

                let work_temp_dir = PathBuf::from(
                    "/tmp/PARTYDECK_TEMP_UNSHARE/"
                ).join(format!("work-{}",fastrand::u64(..)));
                fs::create_dir_all(&work_temp_dir)?;


                let overlay_intermediate_dir = PathBuf::from(
                    "/tmp/PARTYDECK_TEMP_UNSHARE/"
                ).join(format!("overlay_intermediate-{}",fastrand::u64(..)));
                fs::create_dir_all(&overlay_intermediate_dir)?;


                let overlay_dir = if let 
                    Some(overlay_dir) = overlay.clone() {
                    overlay_dir
                } else {
                    let overlay_dir = PathBuf::from(
                        "/tmp/PARTYDECK_TEMP_UNSHARE/"
                    ).join(format!("overlay-{}",fastrand::u64(..)));

                    fs::create_dir_all(&overlay_dir)?;

                    overlay_dir
                };


                let lower_dir = PathBuf::from("/tmp/PARTYDECK_TEMP_UNSHARE/oldroot").join(source.canonicalize()?.strip_prefix("/")?);


                for path in [target, &lower_dir, &work_temp_dir, &overlay_intermediate_dir] {
                    let _ = fs::create_dir_all(
                        path,
                    );
                }
                
                let opts = format!(
                    "lowerdir={},upperdir={},workdir={},userxattr", 
                    lower_dir.canonicalize()?.to_string_lossy(),
                    overlay_dir.canonicalize()?.to_string_lossy(),
                    work_temp_dir.canonicalize()?.to_string_lossy(),
                );


                // Mount works, but only if we dont have circular refrence.

                // mount(
                //     NONE_STR,
                //     target,
                //     Some("overlay"),
                //     MsFlags::empty(),
                //     Some(OsStr::new(&opts)),
                // ).context(format!("Failed to bind overlayfs {:?} - {}", target, opts))?;

                let mut cmd = Command::new("fuse-overlayfs");
                cmd.args(["-o", &opts]);
                cmd.arg(&overlay_intermediate_dir);

                if !cmd.status()?.success() {
                    anyhow::bail!("Fuse overlayfs failed, unknown why. Opts: {}", opts);
                }

                MountType::Bind { target: target.clone(), source: overlay_intermediate_dir, source_inside: true }.execute()?;
            },
            MountType::Bind { target, source, source_inside: bind_inside_container } => {

                let source = if *bind_inside_container {
                    PathBuf::from(source.canonicalize()?)
                } else {
                    PathBuf::from("/tmp/PARTYDECK_TEMP_UNSHARE/oldroot").join(source.canonicalize()?.strip_prefix("/")?)
                };
                // println!("{:?} - {} - {:?}", source.clone(), source.exists(), std::fs::metadata(source.clone()));
                mount(
                    Some(
                        &source
                    ),
                    target,
                    NONE_STR,
                    MsFlags::MS_BIND | MsFlags::MS_SILENT,
                    None::<&OsStr>,
                ).context(format!("Failed to bind mount device {:?}", target))?;
            },
            MountType::Temp { target } => {
                mount(
                    NONE_STR,
                    target,
                    Some("tmpfs"),
                    MsFlags::MS_NOSUID | MsFlags::MS_SILENT,
                    None::<&OsStr>,
                ).context(format!("Failed to mount tmpfs on {:?}", target))?;
            },
            MountType::MkDir { target, fail_if_exists } => {
                if let Err(e) = fs::create_dir_all(
                    target,
                ) && *fail_if_exists {
                    Err(e)?
                }
            },
            MountType::MkFile { target, fail_if_exists } => {
                if let Err(e) = 
                    File::create_new(target.as_path()) 
                    && *fail_if_exists {
                    Err(e)?
                }
            },
            MountType::WriteFile { target, data, overwrite, fail_if_exists } => {
                match if *overwrite {
                    File::create(target)
                } else {
                    File::create_new(target)
                } {
                    Ok(mut file) => {
                        file.write(&data.clone().into_bytes())?;
                        file.flush()?;
                    },
                    Err(e) => {
                        if *fail_if_exists {Err(e)?}
                        return Ok(());
                    },
                }
            },
            MountType::Unmount { target } => {
                if target.exists() {
                    umount2(target, MntFlags::MNT_DETACH).context(format!("Failed to unmount device {:?}", target))?;
                }
            },
            MountType::Unlink { target } => {
                let _ = unlink(target); // I really dont care, this can fail, doesnt affect much.
            },
        }

        Ok(())
    }
}

pub struct NamespaceSetup {
    pub cmd: Command,
    
    pub mounts: Vec<MountType>,
    pub isolate_tmp: bool,

    // pub mount_use_fuseoverlay: bool,

    pub default_partydeck_mounts: bool,
}

#[allow(unused)]
pub struct RemoteNamespace {
    remote_socket: RpcSocket,

    // Namespace process PID, not the child inside the NS.
    namespace_child: Pid,
    namespace_child_pidfd: PidFD,

    // Kept up here so when we drop the namespace, fuse gets closed.
    overlayfs_mounts: Vec<AutoDieChild>,

    pub child: Pid,
    pub child_pidfd: PidFD,
    pub child_stdin: Option<OwnedFd>,
    pub child_stdout: Option<OwnedFd>,
    pub child_stderr: Option<OwnedFd>,

    setup: NamespaceSetup,
}
impl RemoteNamespace {
    pub fn new(mut setup: NamespaceSetup) -> anyhow::Result<Self> {
        // socket::SockProtocol::NetlinkRoute IS WRONG, but it is == 0, so I just am using it rather than unsafe stuff.
        let sockets = socketpair(
            socket::AddressFamily::Unix,
            socket::SockType::Stream,
            socket::SockProtocol::NetlinkRoute,
            socket::SockFlag::empty(),
        ).context("Failed to create socketpair")?;

        let mut fuse_children = vec![];
        let mut new_setup_mounts = vec![];
        for mount in setup.mounts {
            match &mount {
                MountType::FuseOverlay { .. } => {
                    let (generated_mounts, child) = mount.prepare_fuse_overlay().context("Preparing fuse overlayfs")?;
                    fuse_children.push(child);
                    new_setup_mounts.extend_from_slice(&generated_mounts);
                    // std::thread::sleep(Duration::from_secs(100));

                },
                _ => new_setup_mounts.push(mount)
            }
        }
        setup.mounts = new_setup_mounts;


        match unsafe { fork()? } {
            ForkResult::Parent {
                child: namespace_child,
                ..
            } => {
                let namespace_child_pidfd = PidFD::open(namespace_child.as_raw() as u32)?;
                let mut remote_socket = RpcSocket::new(sockets.0);

                let message_reponse = remote_socket.recv_message_with_fds()?;

                if let (
                    RpcMessage::Started {
                        pid,
                        stdin,
                        stdout,
                        stderr,
                    },
                    fds,
                ) = message_reponse
                {
                    Ok(Self {
                        namespace_child,
                        namespace_child_pidfd,
                        remote_socket,

                        overlayfs_mounts: fuse_children,

                        child: Pid::from_raw(pid as libc::pid_t),
                        child_pidfd: PidFD::open_from_fd(&fds[0])?,
                        child_stdin: stdin.map(|f| fds[f].try_clone().unwrap()),
                        child_stdout: stdout.map(|f| fds[f].try_clone().unwrap()),
                        child_stderr: stderr.map(|f| fds[f].try_clone().unwrap()),

                        setup,
                    })
                } else {
                    // signal::kill(namespace_child, signal::Signal::SIGKILL).context("Failed to kill namespace child")?;
                    bail!(
                        "Unknown response setting up namespace: {:?}",
                        message_reponse
                    );
                }
            }
            ForkResult::Child => {

                std::mem::forget(fuse_children); // Owned by main thread. We dont want to destroy on our side, so just forget about it.

                // Unsafe to use `println!` (or `unwrap`) here. See Safety.
                // write(std::io::stdout(), "Correct way to log stuff without crashing\n".as_bytes()).ok();
                let socket = RpcSocket::new(sockets.1);
                // UNWRAP "unsafe" but we dont care :D
                // fork_inner(&mut setup, socket).unwrap();

                // Turns out we do care, this will leave the `exit` syscall to fail, and the process to be a zombie with a fake open window.
                let _ = fork_inner(&mut setup, socket).inspect_err(|e| eprintln!("ERROR IN CONTAINER: {e:?}"));

                unsafe { libc::_exit(0) };
            }
        }
    }

    pub fn wait_container_exit(&mut self) -> anyhow::Result<()> {
        self.namespace_child_pidfd.wait()?;
        Ok(())
    }

    pub fn kill_ns(&mut self) -> anyhow::Result<()> {
        self.namespace_child_pidfd.signal(signal::Signal::SIGKILL)?;
        self.namespace_child_pidfd.wait()?;

        Ok(())
    }

    pub fn bind_device(&mut self, event: String) -> anyhow::Result<()> {
        let dev_input_base = PathBuf::from("/dev/input").join(event);

        self.remote_socket
            .send_message(RpcMessage::Mount(
                MountType::MkFile { target: dev_input_base.clone(), fail_if_exists: false }
            ))?;
        self.remote_socket
            .send_message(RpcMessage::Mount(
                MountType::Bind { target: dev_input_base.clone(), source: dev_input_base, source_inside: false}
            ))?;

        Ok(())
    }
    pub fn unbind_device(&mut self, event: String) -> anyhow::Result<()> {
        let dev_input_base = PathBuf::from("/dev/input").join(event);
        self.remote_socket
            .send_message(RpcMessage::Mount(
                MountType::Unmount { target: dev_input_base.clone() }
            ))?;
        self.remote_socket
            .send_message(RpcMessage::Mount(
                MountType::Unlink { target: dev_input_base.clone() }
            ))?;
        Ok(())
    }

}

fn fork_inner(setup: &mut NamespaceSetup, mut socket: RpcSocket) -> anyhow::Result<()> {
    enter_new_namespace(setup)?;

    let mut child = AutoDieChild(setup.cmd
        .spawn()
        .inspect_err(|_| socket.send_message(RpcMessage::LaunchFailed).unwrap())?);
    let child_pid = child.0.id();

    let child_pidfd = PidFD::open(child_pid)?;

    {
        let mut fds = vec![child_pidfd.as_owned()?];

        let mut push_idx = |fd: BorrowedFd<'_>| {
            fds.push(fd.try_clone_to_owned().unwrap());
            fds.len() - 1
        };

        socket.send_message_with_fds(
            RpcMessage::Started {
                pid: child_pid,
                stdin: child.0.stdin.as_ref().map(|f| push_idx(f.as_fd())),
                stdout: child.0.stdout.as_ref().map(|f| push_idx(f.as_fd())),
                stderr: child.0.stderr.as_ref().map(|f| push_idx(f.as_fd())),
            },
            fds,
        ).context("Failed to send started message to container")?;
    }

    loop {
        let child_poll = poll::PollFd::new(child_pidfd.as_fd(), poll::PollFlags::POLLIN);
        let socket_poll = poll::PollFd::new(
            socket.stream.as_fd(),
            poll::PollFlags::POLLIN | poll::PollFlags::POLLHUP,
        );
        let mut pollfds = [child_poll, socket_poll];

        poll::poll(&mut pollfds, poll::PollTimeout::MAX).context("Failed to poll child and socket")?;

        // child_poll
        if child.0.try_wait()?.is_some() {
            println!("Child in container died, container exiting.");
            return Ok(());
        }

        // Cant use the name for socket_poll, because we moved it to the pollfds.
        if pollfds[1].revents().is_some() {
            match socket.recv_message_with_fds()? {
                (RpcMessage::Closed, _) => {
                    println!("Host died, container exiting.");
                    child.0.kill().context("Failed to kill child when host died")?;
                    return Ok(());
                }
                (RpcMessage::Mount(mount), _) => {
                    mount.execute()?;
                }
                _ => {
                    anyhow::bail!("Got sent some invalid command to container.");
                }
            }
        }
    }
}


fn mount_old_in_new_namespace() -> anyhow::Result<()> {

    let base_unshare_path = PathBuf::from("/newroot/tmp/PARTYDECK_TEMP_UNSHARE");

    // Create fake /dev/input, and keep track of host's input so we can bind later.
    let _ = mkdir(
        &base_unshare_path,
        Mode::from_bits_retain(0o755),
    ); // Ignore if dir already created.


    mount(
        NONE_STR,
        &base_unshare_path,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_SILENT,
        None::<&OsStr>,
    ).context("Failed to mount tmpfs on PARTYDECK_TEMP_UNSHARE")?;


    let oldroot = base_unshare_path.join("oldroot");

    let _ = mkdir(
        &oldroot,
        Mode::from_bits_retain(0o755),
    ); // Ignore if dir already created.

    mount(
        Some("/oldroot/"),
        &oldroot,
        NONE_STR,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    ).context("Failed to bind mount host / to temporary location")?;

    Ok(())
}

fn enter_new_namespace(setup: &NamespaceSetup) -> anyhow::Result<()> {
    let old_uid = nix::unistd::getuid();
    let old_gid = nix::unistd::getgid();

    unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS).context("Failed to unshare namespaces")?;

    write_uid_map(old_uid, old_gid)?;

    setup_roots()?;

    // Dev bind / /
    mount(
        Some("/oldroot"),
        "/newroot",
        NONE_STR,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    ).context("Failed to bind mount /oldroot to /newroot (--dev-bind / /)")?;


    if setup.isolate_tmp {
        mount(
            NONE_STR,
            "/tmp",
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_SILENT,
            None::<&OsStr>,
        ).context("Failed to mount tmpfs on /tmp (isolate tmp stage)")?;
    }


    mount_old_in_new_namespace()?;

    cleanup_enter_roots()?;

    unsafe {
        cvt_libc_err(libc::prctl(
            libc::PR_SET_PDEATHSIG, signal::SIGABRT,
        ).into())?;
    }

    give_all_caps()?;



    let mut mounts = vec![];
    if setup.default_partydeck_mounts {
        mounts.push(MountType::Temp     { target: "/dev/input".into()                                                                       });

        mounts.push(MountType::MkDir    { target: "/dev/input/by-path".into(),  fail_if_exists: true                                        });
        mounts.push(MountType::Bind     { target: "/dev/input/by-path".into(),  source: "/dev/input/by-path".into(), source_inside: false   });
        
        mounts.push(MountType::MkDir    { target: "/dev/input/by-id".into(),    fail_if_exists: true                                        });
        mounts.push(MountType::Bind     { target: "/dev/input/by-id".into(),    source: "/dev/input/by-id".into(), source_inside: false     });

        // I havent had problems with this on host WL or X11 so I just assume its safe and avoids a lot of hastle patching 
        // the out of scope wlroots "issue" that for some reason checks who owns this directory and refuses to launch
        // if its not root or us, and seeing as root -> nobody:nobody, uid != 0. 
        mounts.push(MountType::Temp     { target: "/tmp/.X11-unix".into()                                           });
        // mounts.push(MountType::Bind     { target: "/tmp/.X11-unix".into(),      source: "/tmp/.X11-unix".into()     });
    }
    mounts.extend(setup.mounts.clone());

    for mount in mounts {
        mount.execute()?;
    }

    Ok(())
}

fn give_all_caps() -> anyhow::Result<()>  {
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }

    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    // Using v3 requries 2 length, see man 2 capset.
    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

    let mut header = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
    let mut data = [CapData::default(); 2];

    unsafe {
        cvt_libc_err(libc::syscall(
            libc::SYS_capget,
            &mut header,
            data.as_mut_ptr(),
        ))?;

        // println!("Current capset - {:?} -- {:?}", header, data);

        // Gives all child processes our caps. We dont have to decode just set them.
        data[0].inheritable = data[0].permitted;
        data[1].inheritable = data[1].permitted;

        cvt_libc_err(libc::syscall(
            libc::SYS_capset,
            &mut header,
            data.as_mut_ptr(),
        ))?;

        // Set ambiant caps.
        // This codeblock is AI generated 
        let permitted = [data[0].permitted, data[1].permitted];
        for i in 0..64 {
            let is_set = if i < 32 {
                (permitted[0] & (1 << i)) != 0
            } else {
                (permitted[1] & (1 << (i - 32))) != 0
            };

            if is_set {
                libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_RAISE, i as libc::c_ulong, 0, 0);
            }
        }
    }

    Ok(())
}

fn write_uid_map(uid: nix::unistd::Uid, gid: nix::unistd::Gid) -> anyhow::Result<()> {

    // Maybe 0 0 10000 would work? but looks like maybe I tried that.
    let uid_map_content = format!("{} {} 1\n", uid.as_raw(), uid.as_raw());
    let gid_map_content = format!("{} {} 1\n", gid.as_raw(), gid.as_raw());

    File::create("/proc/self/setgroups")
        .context("Failed to open setgroups file")?
        .write_all("deny\n".as_bytes())
        .context("Failed to write to setgroups file")?;

    File::create("/proc/self/uid_map")
        .context("Failed to open uid_map file")?
        .write_all(uid_map_content.as_bytes())
        .context("Failed to write to uid_map file")?;
    File::create("/proc/self/gid_map")
        .context("Failed to open gid_map file")?
        .write_all(gid_map_content.as_bytes())
        .context("Failed to write to gid_map file")?;

    Ok(())
}

const NONE_STR: Option<&OsStr> = None::<&OsStr>;

fn setup_roots() -> anyhow::Result<()> {
    // Mount to just make sure we are in a valid state (not needed but whatever, maybe also makes changes in this mode (tmpfs) not reflect upwards or into the container)
    mount(
        NONE_STR,
        "/",
        NONE_STR,
        MsFlags::MS_REC | MsFlags::MS_SILENT | MsFlags::MS_SLAVE,
        None::<&OsStr>,
    ).context("Failed to remount host root")?;

    // Normalize new tmpfs.
    mount(
        NONE_STR,
        "/tmp",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_SILENT,
        None::<&OsStr>,
    ).context("Failed to mount tmpfs on /tmp")?;

    // Setup temp files to be filled later :D
    mkdir("/tmp/newroot", Mode::from_bits_retain(0o755)).context("Failed to create /tmp/newroot directory")?;
    mkdir("/tmp/oldroot", Mode::from_bits_retain(0o755)).context("Failed to create /tmp/oldroot directory")?;

    // Make newroot a real mount point (may not be needed)
    mount(
        Some("/tmp/newroot"),
        "/tmp/newroot",
        NONE_STR,
        MsFlags::MS_MGC_VAL | MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    ).context("Failed to mount /tmp/newroot")?;

    // Populates /oldroot (as we are now on /tmp) At this point, we are on a "clean" system on tmpfs.
    pivot_root("/tmp", "/tmp/oldroot").context("Failed to pivot_root to /tmp/oldroot")?;
    

    Ok(())
}

fn cleanup_enter_roots() -> anyhow::Result<()> {
    // No clue.. Permissions reallocation? (may not be needed)
    // Drops SETUID on new root, not sure if needed, but why not...
    mount(
        NONE_STR,
        "/newroot",
        NONE_STR,
        MsFlags::MS_NOSUID
            | MsFlags::MS_REMOUNT
            | MsFlags::MS_BIND
            | MsFlags::MS_SILENT
            | MsFlags::MS_RELATIME,
        None::<&OsStr>,
    ).context("Failed to remount /newroot for permissions")?;

    // Maybe set oldroot to private so unmounting doesnt affect anything? Not sure here
    mount(
        Some("/oldroot"),
        "/oldroot",
        NONE_STR,
        MsFlags::MS_REC | MsFlags::MS_SILENT | MsFlags::MS_PRIVATE,
        None::<&OsStr>,
    ).context("Failed to set /oldroot as private")?;

    // Remove old root
    umount2("/oldroot", MntFlags::MNT_DETACH).context("Failed to unmount /oldroot")?;

    // WOAH can you do this??? Stores a FD outside BEFORE we enter the pivot root
    let old_root = openat(
        AT_FDCWD,
        "/",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    ).context("Failed to open / for dirfd before pivot")?;

    // Switch root to new root.
    chdir("/newroot").context("Failed to chdir to /newroot")?;
    pivot_root(".", ".").context("Failed to pivot_root to new root")?;

    // Clean up after ourselves, removing the old root before we pivoted (works by black magic) [escapes the pivot root]
    fchdir(old_root).context("Failed to fchdir to old_root")?;
    umount2(".", MntFlags::MNT_DETACH).context("Failed to unmount virtual workspace")?;

    // Go back into the pivot_root.
    chdir("/").context("Failed to chdir back to /")?;

    // Drop our permissions to the normal user's
    umask(Mode::from_bits_retain(0o022));

    Ok(())
}

// Copied below from rust stdlib, because they are not public (For some reason) and I didnt want to std::transmute.

fn cvt_libc_err(t: i64) -> std::io::Result<i64> {
    if t == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(t)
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
            fd: fd.try_clone()?,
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
        }).context("Failed to send signal to pidfd")
        .map(std::mem::drop)
    }

    // Note new kernels only. 6.15+ as said from stdlib, but this is handled safely in wait_inner
    fn recover_reaped_exit_code(&mut self) -> anyhow::Result<i32> {
        let mut pidfd_info: libc::pidfd_info = unsafe { core::mem::zeroed() };
        pidfd_info.mask = libc::PIDFD_INFO_EXIT as u64;
        cvt_libc_err(unsafe {
            libc::ioctl(self.fd.as_raw_fd(), libc::PIDFD_GET_INFO, &mut pidfd_info).into()
        }).context("Failed to recover exit code from pidfd")?;

        self.last_exit_code = Some(pidfd_info.exit_code);
        Ok(pidfd_info.exit_code)
    }

    pub fn wait(&mut self) -> anyhow::Result<Option<i32>> {
        self.wait_inner(false)
    }

    pub fn try_wait(&mut self) -> anyhow::Result<Option<i32>> {
        self.wait_inner(true)
    }

    fn wait_inner(&mut self, nonblocking: bool) -> anyhow::Result<Option<i32>> { // TODO WARNING THIS IS USING NEW LINUX KERNEL CALL AS A REQUIREMENT. SHOULD INSTAED CALL TO THE IPC TO GET THIS INFO FROM REAL CHILD TO CHECK IF DEAD.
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
