//! The guest's side of the shared disk (`gse_protocol::share`): the agent
//! mounts it as the disk it is and puts its two folders where `guest`
//! looks for the Inbox and the Outbox. From then on `guest`'s programs read
//! and write the disk directly, at its speed and with no one in between;
//! what the host put there while the environment was stopped is simply
//! there.
//!
//! The host writes its files as root, since it does not know the guest's
//! accounts; they are handed to `guest` here.

use std::fs;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use gse_protocol::share::{INBOX, OUTBOX, SERIAL};
use rustix::fs::{AtFlags, Gid, Mode, OFlags, ResolveFlags, Uid};

/// Where the disk is mounted. The path belongs to root down to the disk, so
/// nothing of `guest`'s can stand in for any part of it.
pub const MOUNT: &str = "/run/gse/share";

/// Whether something is mounted at `path`.
fn mounted(path: &str) -> bool {
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| {
        mounts
            .lines()
            .any(|line| line.split(' ').nth(4) == Some(path))
    })
}

/// The SELinux label the whole disk is mounted under, since its file
/// system was made on the host and holds none: the one a file has that
/// the account living in `home` made in its home. The SELinux user is the
/// account's own and not the one on its home folder, which whoever added
/// the account left there: a confined user may only create what carries
/// its own.
fn home_label(home: &str) -> Option<String> {
    let mut label = vec![0; 256];
    let len = rustix::fs::getxattr(home, "security.selinux", &mut label).ok()?;
    let label = String::from_utf8(label[..len].to_vec()).ok()?;
    let mut fields = label.trim_end_matches('\0').splitn(4, ':');
    let (on_home, _role, _type, range) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    let account = Path::new(home).file_name()?.to_str()?;
    let user = selinux_user(account).unwrap_or_else(|| on_home.to_owned());
    Some(format!("{user}:object_r:user_home_t:{range}"))
}

/// The SELinux user the account `account` logs in as, where the policy
/// names one for it.
fn selinux_user(account: &str) -> Option<String> {
    let policy = fs::read_to_string("/etc/selinux/config")
        .ok()?
        .lines()
        .find_map(|line| line.trim().strip_prefix("SELINUXTYPE=").map(str::to_owned))?;
    fs::read_to_string(format!("/etc/selinux/{}/seusers", policy.trim()))
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next() == Some(account))
                .then(|| fields.next().map(str::to_owned))
                .flatten()
        })
}

fn run(program: &str, arguments: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("starting {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {}: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Mounts the shared disk and puts its folders in place of `~/Inbox` and
/// `~/Outbox` of the account `guest` (`uid`, `gid`, home `home`). Returns
/// whether the Inbox and the Outbox are on the disk now; an environment
/// started without the disk keeps them in `guest`'s home.
pub fn mount(home: &str, uid: u32, gid: u32) -> bool {
    let device = format!("/dev/disk/by-id/virtio-{SERIAL}");
    for _ in 0..50 {
        if Path::new(&device).exists() {
            break;
        }
        sleep(Duration::from_millis(100));
    }
    if !Path::new(&device).exists() {
        eprintln!("agent: no shared disk; the Inbox and the Outbox stay in {home}");
        return false;
    }
    match mount_disk(&device, home, uid, gid) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("agent: the shared disk: {e:#}");
            mounted(MOUNT)
        }
    }
}

fn mount_disk(device: &str, home: &str, uid: u32, gid: u32) -> Result<()> {
    if !mounted(MOUNT) {
        fs::create_dir_all(MOUNT)?;
        // What the guest deletes is given back to the host as it goes.
        let mut options = "nosuid,nodev,discard".to_owned();
        if let Some(label) = home_label(home) {
            options = format!("{options},context=\"{label}\"");
        }
        run("mount", &["-t", "ext4", "-o", &options, device, MOUNT])?;
        // What the host freed while the environment was stopped goes back
        // too; on a large disk that takes a while.
        std::thread::spawn(|| run("fstrim", &[MOUNT]).ok());
    }
    let disk = rustix::fs::open(
        MOUNT,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let home_dir = rustix::fs::open(
        home,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for folder in [INBOX, OUTBOX] {
        match rustix::fs::mkdirat(&disk, folder, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        rustix::fs::chownat(
            &disk,
            folder,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(gid)),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        place(&home_dir, home, folder, uid, gid)
            .with_context(|| format!("putting {folder} into {home}"))?;
    }
    let inbox = rustix::fs::openat2(
        &disk,
        INBOX,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    std::thread::spawn(move || give(inbox, uid, gid));
    Ok(())
}

/// Opens the folder `name` of `dir` itself: `guest` owns what is in its
/// home and may have put a link there.
fn open_folder(dir: &OwnedFd, name: &str) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat2(
        dir,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
}

/// Mounts the disk's `folder` over the one of that name in `guest`'s home.
/// What that one holds from before the environment had a shared disk stays
/// in the home, beside it, under a name that says so.
fn place(home_dir: &OwnedFd, home: &str, folder: &str, uid: u32, gid: u32) -> Result<()> {
    let target = format!("{home}/{folder}");
    if mounted(&target) {
        return Ok(());
    }
    let holds_files = open_folder(home_dir, folder).is_ok_and(|fd| {
        fs::read_dir(format!("/proc/self/fd/{}", fd.as_raw_fd()))
            .is_ok_and(|mut entries| entries.next().is_some())
    });
    if holds_files {
        let kept = (0..100)
            .map(|n| gse_protocol::numbered(&format!("{folder} (home disk)"), n))
            .find(|name| {
                rustix::fs::renameat_with(
                    home_dir,
                    folder,
                    home_dir,
                    name.as_str(),
                    rustix::fs::RenameFlags::NOREPLACE,
                )
                .is_ok()
            });
        if kept.is_none() {
            bail!("what it held cannot be moved aside");
        }
    }
    match rustix::fs::mkdirat(home_dir, folder, Mode::from_raw_mode(0o755)) {
        Ok(()) => rustix::fs::chownat(
            home_dir,
            folder,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(gid)),
            AtFlags::SYMLINK_NOFOLLOW,
        )?,
        Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    // Mounted onto the open folder itself, by the kernel and not along a
    // path, so the mount lands on that folder and nowhere a link of
    // `guest`'s points.
    let onto = open_folder(home_dir, folder)?;
    rustix::mount::mount_bind(
        format!("{MOUNT}/{folder}"),
        format!("/proc/self/fd/{}", onto.as_raw_fd()),
    )?;
    Ok(())
}

/// Hands every file and folder below the folder `dir` that belongs to root
/// to `guest`: those are what the host put there. `guest` owns the folders
/// above them and can swap any name for a link meanwhile, so each is
/// reached from its open folder and by its name alone, never along a path.
fn give(dir: OwnedFd, uid: u32, gid: u32) {
    let mut pending = vec![dir];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = rustix::fs::Dir::read_from(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            let Ok(stat) = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            if stat.st_uid == 0 {
                rustix::fs::chownat(
                    &dir,
                    name,
                    Some(Uid::from_raw(uid)),
                    Some(Gid::from_raw(gid)),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .ok();
            }
            if rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::Directory
                && let Ok(folder) = rustix::fs::openat2(
                    &dir,
                    name,
                    OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
                )
            {
                pending.push(folder);
            }
        }
    }
}

/// Writes out what the disk still holds in memory.
pub fn sync() -> Result<()> {
    let disk = rustix::fs::open(MOUNT, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    rustix::fs::syncfs(&disk)?;
    Ok(())
}
