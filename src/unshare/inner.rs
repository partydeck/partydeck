use std::{
    ffi::OsStr,
    fs::File,
    io::Write,
    os::fd::{AsFd, BorrowedFd},
    path::PathBuf,
};

use anyhow::Context;
use nix::{
    fcntl::{AT_FDCWD, OFlag, openat},
    libc::{self},
    mount::{MntFlags, MsFlags, mount, umount2},
    poll,
    sched::{CloneFlags, unshare},
    sys::{
        signal,
        stat::{Mode, umask},
    },
    unistd::{chdir, fchdir, mkdir, pivot_root},
};

use super::helper::*;
use super::outer::*;

pub fn fork_inner(setup: &mut NamespaceSetup, mut socket: RpcSocket) -> anyhow::Result<()> {
    let mut mounts = ReverseDropVec(vec![]);
    enter_new_namespace(setup, &mut mounts.0).context("Entering namespace")?;

    let namespace_user_file = File::open("/proc/self/ns/user")?;

    let mut child = AutoDieChild(
        setup
            .cmd
            .spawn()
            .inspect_err(|_| drop(socket.send_message(RpcMessage::LaunchFailed))).context("Failed to launch inner unshare program. In partydeck, this most likely means gamescope is missing.")?,
    );
    let child_pid = child.0.id();

    let child_pidfd = PidFD::open(child_pid)?;

    {
        let mut fds = vec![child_pidfd.as_owned()?];

        let mut push_idx = |fd: BorrowedFd<'_>| {
            fds.push(fd.try_clone_to_owned().unwrap());
            fds.len() - 1
        };

        socket
            .send_message_with_fds(
                RpcMessage::Started {
                    pid: child_pid,
                    stdin: child.0.stdin.as_ref().map(|f| push_idx(f.as_fd())),
                    stdout: child.0.stdout.as_ref().map(|f| push_idx(f.as_fd())),
                    stderr: child.0.stderr.as_ref().map(|f| push_idx(f.as_fd())),
                    namespace_user_file: push_idx(namespace_user_file.as_fd()),
                },
                fds,
            )
            .context("Failed to send started message to container")?;
    }

    loop {
        let child_poll = poll::PollFd::new(child_pidfd.as_fd(), poll::PollFlags::POLLIN);
        let socket_poll = poll::PollFd::new(
            socket.stream.as_fd(),
            poll::PollFlags::POLLIN | poll::PollFlags::POLLHUP,
        );
        let mut pollfds = [child_poll, socket_poll];

        poll::poll(&mut pollfds, poll::PollTimeout::MAX)
            .context("Failed to poll child and socket")?;

        // child_poll
        if child.0.try_wait().context("Waiting to see if child in container died")?.is_some() {
            println!("Child in container died, container exiting.");
            return Ok(());
        }

        // Cant use the name for socket_poll, because we moved it to the pollfds.
        if pollfds[1].revents().is_some() {
            match socket.recv_message_with_fds().context("Receiving commands from inner unshare")? {
                (RpcMessage::Closed, _) => {
                    println!("Host died, container exiting.");
                    child
                        .0
                        .kill()
                        .context("Failed to kill child when host died")?;
                    return Ok(());
                }
                (RpcMessage::Mount(mount), _) => {
                    mounts.0.extend(mount.execute().context("Executing requested post-start mount operation")?);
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
    let _ = mkdir(&base_unshare_path, Mode::from_bits_retain(0o755)); // Ignore if dir already created.

    mount(
        NONE_STR,
        &base_unshare_path,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_SILENT,
        None::<&OsStr>,
    )
    .context("Failed to mount tmpfs on PARTYDECK_TEMP_UNSHARE")?;

    let oldroot = base_unshare_path.join("oldroot");

    let _ = mkdir(&oldroot, Mode::from_bits_retain(0o755)); // Ignore if dir already created.

    mount(
        Some("/oldroot/"),
        &oldroot,
        NONE_STR,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    )
    .context("Failed to bind mount host / to temporary location")?;

    Ok(())
}

fn enter_new_namespace(
    setup: &NamespaceSetup,
    mounts_drop: &mut Vec<UnmountReference>,
) -> anyhow::Result<()> {
    let old_uid = nix::unistd::getuid();
    let old_gid = nix::unistd::getgid();

    unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)
        .context("Failed to unshare namespaces")?;

    write_uid_map(old_uid, old_gid).context("Writing uid map")?;

    setup_roots().context("Setting up root mount for pivot")?;

    // Dev bind / /
    mount(
        Some("/oldroot"),
        "/newroot",
        NONE_STR,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    )
    .context("Failed to bind mount /oldroot to /newroot (--dev-bind / /)")?;

    if setup.isolate_tmp {
        mount(
            NONE_STR,
            "/tmp",
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_SILENT,
            None::<&OsStr>,
        )
        .context("Failed to mount tmpfs on /tmp (isolate tmp stage)")?;
    }

    mount_old_in_new_namespace().context("Remounting root in the container.")?;

    cleanup_enter_roots().context("Cleaning up our mount temp files.")?;

    unsafe {
        cvt_libc_err(libc::prctl(libc::PR_SET_PDEATHSIG, signal::SIGABRT).into()).context("Setting inner parent death signal")?;
    }

    give_all_caps().context("Upgrading child process caps")?;

    let mut mounts = vec![];
    if setup.default_partydeck_mounts {
        mounts.push(MountType::Temp {
            target: "/dev/input".into(),
        });

        mounts.push(MountType::MkDir {
            target: "/dev/input/by-path".into(),
            fail_if_exists: true,
        });
        mounts.push(MountType::Bind {
            target: "/dev/input/by-path".into(),
            source: "/dev/input/by-path".into(),
            source_inside: false,
        });

        mounts.push(MountType::MkDir {
            target: "/dev/input/by-id".into(),
            fail_if_exists: true,
        });
        mounts.push(MountType::Bind {
            target: "/dev/input/by-id".into(),
            source: "/dev/input/by-id".into(),
            source_inside: false,
        });

        // I havent had problems with this on host WL or X11 so I just assume its safe and avoids a lot of hassle patching
        // the out of scope wlroots "issue" that for some reason checks who owns this directory and refuses to launch
        // if its not root or us, and seeing as root -> nobody:nobody, uid != 0.
        mounts.push(MountType::Temp {
            target: "/tmp/.X11-unix".into(),
        });
        // mounts.push(MountType::Bind     { target: "/tmp/.X11-unix".into(),      source: "/tmp/.X11-unix".into()     });
    }


    // I am just splitting this mount process to make the logs distinct.
    for mount in &mounts {
        mounts_drop.extend(mount.execute().context("Mounting the namespace's default mounts")?);
    }

    for mount in &setup.mounts {
        mounts_drop.extend(mount.execute().context("Mounting the requested user mounts")?);
    }

    mounts.extend(setup.mounts.clone());


    Ok(())
}

fn give_all_caps() -> anyhow::Result<()> {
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

    // Using v3 requires 2 length, see man 2 capset.
    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];

    unsafe {
        cvt_libc_err(libc::syscall(
            libc::SYS_capget,
            &mut header,
            data.as_mut_ptr(),
        )).context("Getting current capset")?;

        // println!("Current capset - {:?} -- {:?}", header, data);

        // Gives all child processes our caps. We dont have to decode just set them.
        data[0].inheritable = data[0].permitted;
        data[1].inheritable = data[1].permitted;

        cvt_libc_err(libc::syscall(
            libc::SYS_capset,
            &mut header,
            data.as_mut_ptr(),
        )).context("Updating capset")?;

        // Set ambient caps.
        // This codeblock is AI generated
        let permitted = [data[0].permitted, data[1].permitted];
        for i in 0..64 {
            let is_set = if i < 32 {
                (permitted[0] & (1 << i)) != 0
            } else {
                (permitted[1] & (1 << (i - 32))) != 0
            };

            if is_set {
                // Ignore result, we just hope it works, but not fully needed
                let _ = libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_RAISE,
                    i as libc::c_ulong,
                    0,
                    0,
                );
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

fn setup_roots() -> anyhow::Result<()> {
    // Mount to just make sure we are in a valid state (not needed but whatever, maybe also makes changes in this mode (tmpfs) not reflect upwards or into the container)
    mount(
        NONE_STR,
        "/",
        NONE_STR,
        MsFlags::MS_REC | MsFlags::MS_SILENT | MsFlags::MS_SLAVE,
        None::<&OsStr>,
    )
    .context("Failed to remount host root")?;

    // Normalize new tmpfs.
    mount(
        NONE_STR,
        "/tmp",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_SILENT,
        None::<&OsStr>,
    )
    .context("Failed to mount tmpfs on /tmp")?;

    // Setup temp files to be filled later :D
    mkdir("/tmp/newroot", Mode::from_bits_retain(0o755))
        .context("Failed to create /tmp/newroot directory")?;
    mkdir("/tmp/oldroot", Mode::from_bits_retain(0o755))
        .context("Failed to create /tmp/oldroot directory")?;

    // Make newroot a real mount point (may not be needed)
    mount(
        Some("/tmp/newroot"),
        "/tmp/newroot",
        NONE_STR,
        MsFlags::MS_MGC_VAL | MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SILENT,
        None::<&OsStr>,
    )
    .context("Failed to mount /tmp/newroot")?;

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
    )
    .context("Failed to remount /newroot for permissions")?;

    // Maybe set oldroot to private so unmounting doesnt affect anything? Not sure here
    mount(
        Some("/oldroot"),
        "/oldroot",
        NONE_STR,
        MsFlags::MS_REC | MsFlags::MS_SILENT | MsFlags::MS_PRIVATE,
        None::<&OsStr>,
    )
    .context("Failed to set /oldroot as private")?;

    // Remove old root
    umount2("/oldroot", MntFlags::MNT_DETACH).context("Failed to unmount /oldroot")?;

    // WOAH can you do this??? Stores a FD outside BEFORE we enter the pivot root
    let old_root = openat(
        AT_FDCWD,
        "/",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .context("Failed to open / for dirfd before pivot")?;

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
