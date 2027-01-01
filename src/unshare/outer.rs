use std::{
    ffi::c_int,
    fs::{File, Metadata},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::PathBuf,
    process::Command,
    thread::sleep,
    time::Duration,
};

use anyhow::{Context, bail};
use nix::{
    libc::{self},
    sys::{
        signal,
        socket::{self, socketpair},
    },
    unistd::{ForkResult, Pid, fork},
};

use super::helper::*;
use super::inner::fork_inner;

pub struct NamespaceSetup {
    pub cmd: Command,

    pub mounts: Vec<MountType>,
    pub isolate_tmp: bool,

    pub default_partydeck_mounts: bool,
}

#[allow(unused)]
pub struct RemoteNamespace {
    remote_socket: RpcSocket,

    // Namespace process PID, not the child inside the NS.
    namespace_child: Pid,
    namespace_child_pidfd: PidFD,

    pub child: Pid,
    pub child_pidfd: PidFD,
    pub child_stdin: Option<OwnedFd>,
    pub child_stdout: Option<OwnedFd>,
    pub child_stderr: Option<OwnedFd>,

    pub namespace_user_file: (Metadata, File),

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
        )
        .context("Failed to create socketpair")?;

        match unsafe { fork().context("Trying to clone for unshare")? } {
            ForkResult::Parent {
                child: namespace_child,
                ..
            } => {
                let namespace_child_pidfd = PidFD::open(namespace_child.as_raw() as u32)?;
                let mut remote_socket = RpcSocket::new(sockets.0);

                let message_response = remote_socket.recv_message_with_fds().context("Waiting on unshare child process stats")?;

                if let (
                    RpcMessage::Started {
                        pid,
                        stdin,
                        stdout,
                        stderr,
                        namespace_user_file,
                    },
                    fds,
                ) = message_response
                {
                    let namespace_user_file: File =
                        fds[namespace_user_file].try_clone().unwrap().into();

                    Ok(Self {
                        namespace_child,
                        namespace_child_pidfd,
                        remote_socket,

                        child: Pid::from_raw(pid as libc::pid_t),
                        child_pidfd: PidFD::open_from_fd(&fds[0])?,
                        child_stdin: stdin.map(|f| fds[f].try_clone().unwrap()),
                        child_stdout: stdout.map(|f| fds[f].try_clone().unwrap()),
                        child_stderr: stderr.map(|f| fds[f].try_clone().unwrap()),

                        namespace_user_file: (namespace_user_file.metadata().context("Getting metadata for identifying children in unshare")?, namespace_user_file),

                        setup,
                    })
                } else {
                    // signal::kill(namespace_child, signal::Signal::SIGKILL).context("Failed to kill namespace child")?;
                    bail!(
                        "Unknown response setting up namespace: {:?}",
                        message_response
                    );
                }
            }
            ForkResult::Child => {
                // Unsafe to use `println!` (or `unwrap`) here. See Safety.
                // write(std::io::stdout(), "Correct way to log stuff without crashing\n".as_bytes()).ok();
                let socket = RpcSocket::new(sockets.1);
                // UNWRAP "unsafe" but we dont care :D
                // fork_inner(&mut setup, socket).unwrap();

                // Turns out we do care, this will leave the `exit` syscall to fail, and the process to be a zombie with a fake open window.
                let _ = fork_inner(&mut setup, socket)
                    .inspect_err(|e| eprintln!("ERROR IN CONTAINER: {e:#?}"));

                unsafe { libc::_exit(0) };
            }
        }
    }

    pub fn wait_container_exit(&mut self) -> anyhow::Result<()> {
        self.namespace_child_pidfd.wait().context("Waiting container exit")?;
        Ok(())
    }

    pub fn kill_ns(&mut self) -> anyhow::Result<()> {
        self.try_kill_all_pids_inside_container(signal::Signal::SIGQUIT as i32);
        let _ = self.remote_socket.send_message(RpcMessage::Closed)?;

        sleep(Duration::from_millis(20));

        self.try_kill_all_pids_inside_container(signal::Signal::SIGKILL as i32);
        let _ = self.namespace_child_pidfd.signal(signal::Signal::SIGKILL);
        self.wait_container_exit()?;

        Ok(())
    }

    pub fn bind_device(&mut self, event: String) -> anyhow::Result<()> {
        let dev_input_base = PathBuf::from("/dev/input").join(event);

        self.remote_socket
            .send_message(RpcMessage::Mount(MountType::MkFile {
                target: dev_input_base.clone(),
                fail_if_exists: false,
            }))?;
        self.remote_socket
            .send_message(RpcMessage::Mount(MountType::Bind {
                target: dev_input_base.clone(),
                source: dev_input_base,
                source_inside: false,
            }))?;

        Ok(())
    }
    pub fn unbind_device(&mut self, event: String) -> anyhow::Result<()> {
        let dev_input_base = PathBuf::from("/dev/input").join(event);
        self.remote_socket
            .send_message(RpcMessage::Mount(MountType::Unmount {
                target: dev_input_base.clone(),
                fail: false,
            }))?;
        self.remote_socket
            .send_message(RpcMessage::Mount(MountType::Unlink {
                target: dev_input_base.clone(),
                fail: false,
            }))?;
        Ok(())
    }

    pub fn mount(&mut self, mnt: MountType) -> anyhow::Result<()> {
        self.remote_socket.send_message(RpcMessage::Mount(mnt))?;
        Ok(())
    }

    pub fn is_pid_inside_container(&self, pid: i32) -> anyhow::Result<bool> {
        let file_metadata = File::open(format!("/proc/{pid}/ns/user")).with_context(||format!("Getting ns information for pid {pid}"))?.metadata().with_context(||format!("Getting ns metadata information for pid {pid}"))?;
        Ok(self.namespace_user_file.0.dev() == file_metadata.dev()
            && self.namespace_user_file.0.ino() == file_metadata.ino()
            && true)
    }

    pub fn get_all_pids_inside_container(&self) -> anyhow::Result<Vec<i32>> {
        let mut pids = Vec::new();

        for entry in std::fs::read_dir("/proc").context("Reading all system processes for children check")? {
            let entry = entry.context("Reading pids in proc list for children check")?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };

            match self.is_pid_inside_container(pid) {
                Ok(true) => pids.push(pid),
                _ => {}
            }
        }

        Ok(pids)
    }

    pub fn try_kill_all_pids_inside_container(&self, sig: c_int) {
        unsafe {
            let _ = libc::kill(-self.namespace_child.as_raw(), sig);

            let Ok(pids) = self.get_all_pids_inside_container() else {
                return;
            };
            for pid in pids {
                let _ = libc::kill(pid, sig);
            }
        }
    }
}

impl Drop for RemoteNamespace {
    fn drop(&mut self) {
        let _ = self.kill_ns();
    }
}
