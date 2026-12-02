//! The shared disk of an environment (`gse_protocol::share`): a sparse file
//! with an ext4 file system that the environment mounts as a disk of its
//! own and keeps `guest`'s Inbox and Outbox on. While the environment is
//! stopped the service puts files onto it, lists it, reads files off it and
//! removes them; while it runs the disk belongs to the guest alone and
//! files move through the agent.
//!
//! The host never mounts the disk: what is on it was written by the guest,
//! and a file system is too much for the host's kernel to take from there.
//! e2fsprogs works on it instead (`mke2fs`, `e2fsck`, `debugfs`), as the
//! unprivileged account [`antivirus::ACCOUNT`](crate::antivirus::ACCOUNT)
//! and on a descriptor the service hands over, so a file system made to
//! break them breaks a process that can reach nothing but the disk.
//!
//! `debugfs` writes a file four kilobytes at a time, about a seventh of
//! what the disk under it takes. A put therefore has it only make the
//! file and allocate its blocks; the service then writes the bytes straight
//! into those blocks. libext2fs marks blocks it allocates without writing
//! as unwritten, which reads back as zeros, so the service clears that mark
//! in the file's extents itself ([`mark_written`]). That is a change to two
//! bytes of an extent; it needs a file system without metadata checksums,
//! which is how [`Share::open`] makes it and what a put checks first.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use gse_protocol::share::{INBOX, LABEL, OUTBOX};
use gse_protocol::{GuestFile, GuestFiles, numbered};

use crate::copy::{Counted, PACE, Stopped, is_stopped};
use crate::take::{Source, plain};

/// The disk's file in an environment's folder.
const FILE: &str = "share.img";
/// How large the disk is for the guest. The file is sparse: it takes on the
/// host what is written into it.
const SIZE: u64 = 512 << 30;
/// The block size the disk is made with.
const BLOCK: u64 = 4096;
/// An extent's length field above this marks it unwritten, and holds the
/// length plus this.
const UNWRITTEN: u16 = 32768;
/// Where an inode keeps its extents.
const INODE_EXTENTS: u64 = 0x28;
/// The most folders a listing looks into.
const MAX_FOLDERS: usize = 10_000;
/// How deep a listing goes.
const MAX_DEPTH: usize = 16;
/// The longest path a put names: `debugfs` reads its commands in lines of
/// eight kilobytes.
const MAX_PATH: usize = 2000;
/// How long `debugfs` may take over the commands of one call; reading a
/// file's bytes is bounded by its size instead.
const TOOL_TIMEOUT: Duration = Duration::from_secs(300);

/// Where the shared disk of the environment in `dir` is.
pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

static COMMAND_FILES: AtomicU64 = AtomicU64::new(0);

/// How e2fsprogs is run on a disk.
#[derive(Debug, Clone)]
pub struct Tools {
    /// The user and group they run as; the caller's when `None`.
    ids: Option<(u32, u32)>,
    /// A folder for the files of commands `debugfs` reads, which that user
    /// can reach.
    scratch: PathBuf,
}

impl Tools {
    /// As the service runs them: without privileges, their command files in
    /// the service's state folder.
    pub fn confined() -> Result<Self> {
        Ok(Self {
            ids: Some(crate::antivirus::account_ids()?),
            scratch: PathBuf::from(crate::STATE_DIR),
        })
    }

    /// `program` with the disk as its standard input, where it opens it as
    /// `/proc/self/fd/0`: the folders above the disk are closed to it.
    fn command(&self, program: &str, disk: &File) -> Result<Command> {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C")
            .current_dir("/")
            .stdin(Stdio::from(disk.try_clone()?));
        if let Some((uid, gid)) = self.ids {
            command.uid(uid).gid(gid);
        }
        Ok(command)
    }
}

const DISK: &str = "/proc/self/fd/0";

/// Runs `command` to its end with both its outputs read as one text, and
/// kills it after `timeout`; returns its exit code and what it wrote.
fn run(mut command: Command, timeout: Duration) -> Result<(i32, String)> {
    let program = command.get_program().to_string_lossy().into_owned();
    let (mut reader, writer) = io::pipe()?;
    command.stdout(writer.try_clone()?).stderr(writer);
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    // The command holds the only writing ends once it is dropped here.
    drop(command);
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).ok();
        bytes
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            bail!("{program} did not end in {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let bytes = output.join().unwrap_or_default();
    Ok((
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

/// An extent of a file: `len` blocks from the block `logical` of the file
/// lie from the block `physical` of the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Extent {
    logical: u64,
    physical: u64,
    len: u64,
}

/// Where a file's blocks are, and where its extents are written down.
#[derive(Debug, Default, PartialEq, Eq)]
struct Layout {
    extents: Vec<Extent>,
    /// The blocks that hold extents; none when they fit in the inode.
    leaves: Vec<u64>,
}

/// Reads what `dump_extents` printed: lines of the level and the tree's
/// depth, the entry and how many there are, the logical blocks, the
/// physical ones and the length. An entry above the lowest level names a
/// block of the tree; one a single block long has no ranges.
fn parse_extents(output: &str) -> Layout {
    let mut layout = Layout::default();
    for line in output.lines() {
        let spaced = line.replace('/', " ");
        let words: Vec<&str> = spaced.split_whitespace().collect();
        let number = |at: usize| words.get(at).and_then(|w| w.parse::<u64>().ok());
        let (Some(level), Some(depth), Some(_), Some(_), Some(logical)) =
            (number(0), number(1), number(2), number(3), number(4))
        else {
            continue;
        };
        let ranged = words.get(5) == Some(&"-");
        let physical_at = if ranged { 7 } else { 5 };
        let Some(physical) = number(physical_at) else {
            continue;
        };
        if level < depth {
            if level + 1 == depth {
                layout.leaves.push(physical);
            }
            continue;
        }
        let len_at = if words.get(physical_at + 1) == Some(&"-") {
            physical_at + 3
        } else {
            physical_at + 1
        };
        let Some(len) = number(len_at) else {
            continue;
        };
        layout.extents.push(Extent {
            logical,
            physical,
            len,
        });
    }
    layout
}

/// Where `imap` says an inode is: the byte it starts at.
fn parse_imap(output: &str) -> Option<u64> {
    let after = output.split("located at block ").nth(1)?;
    let (block, rest) = after.split_once(',')?;
    let offset = rest.trim().strip_prefix("offset 0x")?;
    let offset: String = offset.chars().take_while(char::is_ascii_hexdigit).collect();
    Some(block.trim().parse::<u64>().ok()? * BLOCK + u64::from_str_radix(&offset, 16).ok()?)
}

/// Clears the unwritten mark of every extent in the extent block (or the
/// inode's extent area) at the byte `at` of `disk`, so what is written into
/// its blocks is what a read gives.
fn mark_written(disk: &File, at: u64) -> Result<()> {
    let mut header = [0_u8; 12];
    disk.read_exact_at(&mut header, at)?;
    let field = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
    let (magic, entries, max, depth) = (field(0), field(2), field(4), field(6));
    if magic != 0xF30A || depth != 0 || entries > max || max > 340 {
        bail!("no extents where the file's should be");
    }
    for entry in 0..u64::from(entries) {
        let len_at = at + 12 + entry * 12 + 4;
        let mut len = [0_u8; 2];
        disk.read_exact_at(&mut len, len_at)?;
        let len = u16::from_le_bytes(len);
        if len > UNWRITTEN {
            disk.write_all_at(&(len - UNWRITTEN).to_le_bytes(), len_at)?;
        }
    }
    Ok(())
}

/// One line of `ls -p`.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    inode: u64,
    /// Its type and permissions as the inode has them.
    mode: u32,
    name: String,
    size: u64,
}

impl Listed {
    const fn is_folder(&self) -> bool {
        self.mode & 0o170_000 == 0o040_000
    }

    const fn is_file(&self) -> bool {
        self.mode & 0o170_000 == 0o100_000
    }
}

/// Whether a file or folder may go by `name` here: what a path may hold,
/// and nothing that would end the line `debugfs` reads or prints it on.
fn nameable(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains('/')
        && !name.chars().any(char::is_control)
        && !name.contains(char::REPLACEMENT_CHARACTER)
}

/// Reads what `ls -p` printed: `/inode/mode/uid/gid/name/size/` for each
/// entry. The disk's names are the guest's, so a line that reads as
/// anything else is left out, and so is a name no path could hold.
fn parse_listing(output: &str) -> Vec<Listed> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.strip_prefix('/')?.splitn(5, '/');
            let inode = fields.next()?.parse().ok()?;
            let mode = u32::from_str_radix(fields.next()?, 8).ok()?;
            let (_uid, _gid) = (fields.next()?, fields.next()?);
            let (name, size) = fields.next()?.strip_suffix('/')?.rsplit_once('/')?;
            nameable(name).then(|| Listed {
                inode,
                mode,
                name: name.to_owned(),
                size: size.parse().unwrap_or(0),
            })
        })
        .collect()
}

/// `path` as a word of a `debugfs` command.
fn quoted(path: &str) -> String {
    format!("\"{}\"", path.replace('"', "\"\""))
}

/// A file found on the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// Its path below the Inbox or the Outbox.
    path: String,
    inode: u64,
    size: u64,
}

/// What the file system says of itself.
#[derive(Debug)]
struct Facts {
    features: Vec<String>,
    block_size: u64,
    blocks: u64,
    free_blocks: u64,
}

/// A file a put is about to write.
struct Planned {
    /// Its path on the disk, from the root.
    path: String,
    size: u64,
    executable: bool,
    from: File,
}

/// The shared disk of a stopped environment.
pub struct Share {
    disk: File,
    tools: Tools,
}

impl Share {
    /// Opens the shared disk of the environment in `dir`, made first when
    /// there is none, and brings its file system in order: a guest that was
    /// stopped leaves a journal to replay.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_sized(dir, Tools::confined()?, SIZE)
    }

    fn open_sized(dir: &Path, tools: Tools, size: u64) -> Result<Self> {
        let path = path(dir);
        let options = || {
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).mode(0o600);
            options
        };
        let shown = path.display();
        let share = match options().create_new(true).open(&path) {
            Ok(disk) => {
                let share = Self { disk, tools };
                if let Err(e) = share.format(size) {
                    fs::remove_file(&path).ok();
                    return Err(e).with_context(|| format!("making {shown}"));
                }
                share
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self {
                disk: options().open(&path).with_context(|| format!("{shown}"))?,
                tools,
            },
            Err(e) => return Err(e).with_context(|| format!("{shown}")),
        };
        share.own()?;
        share.check()?;
        Ok(share)
    }

    /// Gives the disk's file to the account the tools run as.
    fn own(&self) -> Result<()> {
        if let Some((uid, gid)) = self.tools.ids {
            std::os::unix::fs::fchown(&self.disk, Some(uid), Some(gid))?;
        }
        Ok(())
    }

    /// Makes the file system: ext4 without metadata checksums (see the
    /// module), without reserved blocks, with an inode for every 256 KiB,
    /// and with nothing written that can wait, so a new disk takes some
    /// 40 MiB on the host. `mke2fs` may discard the file: told not to, it
    /// writes every inode table out, half a gigabyte of zeros.
    fn format(&self, size: u64) -> Result<()> {
        self.disk.set_len(size)?;
        self.own()?;
        let mut mke2fs = self.tools.command("mke2fs", &self.disk)?;
        mke2fs.args(["-q", "-F", "-t", "ext4", "-L", LABEL, "-b"]);
        mke2fs.arg(BLOCK.to_string());
        mke2fs.args(["-m", "0", "-i", "262144", "-O", "^metadata_csum"]);
        mke2fs.args(["-E", "lazy_itable_init=1,lazy_journal_init=1"]);
        mke2fs.arg(DISK);
        let (code, output) = run(mke2fs, TOOL_TIMEOUT)?;
        if code != 0 {
            bail!("mke2fs failed: {}", output.trim());
        }
        Ok(())
    }

    /// Replays the journal and repairs what `e2fsck` repairs by itself.
    fn check(&self) -> Result<()> {
        let fsck = |arguments: &[&str]| -> Result<i32> {
            let mut e2fsck = self.tools.command("e2fsck", &self.disk)?;
            e2fsck.args(arguments).arg(DISK);
            Ok(run(e2fsck, TOOL_TIMEOUT)?.0)
        };
        // 1 and 2 say that errors were corrected; from 4 on some are left.
        if fsck(&["-p"])? < 4 || fsck(&["-f", "-y"])? < 4 {
            return Ok(());
        }
        bail!("the sandbox left its shared disk damaged beyond repair; a reset makes a new one")
    }

    /// Runs `commands` in one `debugfs`, changing the disk when `write`;
    /// returns what each printed, in order.
    fn debugfs(&self, write: bool, commands: &[String]) -> Result<Vec<String>> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let file = self.tools.scratch.join(format!(
            "share-{}-{}.commands",
            std::process::id(),
            COMMAND_FILES.fetch_add(1, Ordering::SeqCst)
        ));
        let mut text = commands.join("\n");
        text.push('\n');
        let written = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(&file)
            .and_then(|mut out| {
                if let Some((_, gid)) = self.tools.ids {
                    std::os::unix::fs::fchown(&out, None, Some(gid))?;
                }
                out.write_all(text.as_bytes())
            });
        let outcome = written.map_err(anyhow::Error::from).and_then(|()| {
            let mut debugfs = self.tools.command("debugfs", &self.disk)?;
            if write {
                debugfs.arg("-w");
            }
            debugfs.arg("-f").arg(&file).arg(DISK);
            run(debugfs, TOOL_TIMEOUT)
        });
        fs::remove_file(&file).ok();
        let (_, output) = outcome?;
        // Each command is printed before what it prints.
        let mut outputs = vec![String::new(); commands.len()];
        let mut current = None;
        for line in output.lines() {
            let next = current.map_or(0, |at: usize| at + 1);
            let begins = line
                .strip_prefix("debugfs: ")
                .is_some_and(|command| commands.get(next).is_some_and(|c| c == command));
            if begins {
                current = Some(next);
            } else if let Some(at) = current {
                outputs[at].push_str(line);
                outputs[at].push('\n');
            }
        }
        if current != Some(commands.len() - 1) {
            bail!("debugfs broke off on the shared disk");
        }
        Ok(outputs)
    }

    fn facts(&self) -> Result<Facts> {
        let output = self
            .debugfs(false, &["show_super_stats -h".to_owned()])?
            .remove(0);
        let field = |name: &str| {
            output
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
                .map(str::trim)
        };
        let number = |name: &str| field(name).and_then(|value| value.parse::<u64>().ok());
        Ok(Facts {
            features: field("Filesystem features")
                .context("the shared disk holds no file system")?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            block_size: number("Block size").unwrap_or(0),
            blocks: number("Block count").unwrap_or(0),
            free_blocks: number("Free blocks").unwrap_or(0),
        })
    }

    /// The regular files below the folder `root` of the disk's root, by
    /// their paths below it; none when there is no such folder.
    fn walk(&self, root: &str) -> Result<Vec<Found>> {
        let mut found = Vec::new();
        // The folders of one level, each as `debugfs` is to find it and
        // with the path its entries go under.
        let mut level = vec![(quoted(&format!("/{root}")), String::new())];
        let mut seen = 0;
        for _ in 0..MAX_DEPTH {
            let commands: Vec<String> = level.iter().map(|(at, _)| format!("ls -p {at}")).collect();
            let outputs = self.debugfs(false, &commands)?;
            let mut below = Vec::new();
            for ((_, prefix), output) in level.iter().zip(&outputs) {
                for entry in parse_listing(output) {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    if entry.is_folder() && seen < MAX_FOLDERS {
                        seen += 1;
                        below.push((format!("<{}>", entry.inode), path));
                    } else if entry.is_file() && found.len() < gse_protocol::agent::MAX_FILES {
                        found.push(Found {
                            path,
                            inode: entry.inode,
                            size: entry.size,
                        });
                    }
                }
            }
            if below.is_empty() {
                break;
            }
            level = below;
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    }

    /// What the Inbox and the Outbox hold.
    pub fn files(&self) -> Result<GuestFiles> {
        let listed = |root: &str| -> Result<Vec<GuestFile>> {
            Ok(self
                .walk(root)?
                .into_iter()
                .map(|f| GuestFile {
                    path: f.path,
                    size: f.size,
                })
                .collect())
        };
        Ok(GuestFiles {
            inbox: listed(INBOX)?,
            outbox: listed(OUTBOX)?,
        })
    }

    /// The Outbox, for a take to read from.
    pub fn outbox(&self) -> Result<Outbox<'_>> {
        Ok(Outbox {
            share: self,
            files: self
                .walk(OUTBOX)?
                .into_iter()
                .map(|f| (f.path, (f.inode, f.size)))
                .collect(),
        })
    }

    /// Copies the file `inode`, `size` bytes long, into `to`.
    fn read(&self, inode: u64, size: u64, to: &mut dyn io::Write) -> Result<u64> {
        let mut debugfs = self.tools.command("debugfs", &self.disk)?;
        debugfs
            .args(["-R", &format!("cat <{inode}>"), DISK])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = debugfs.spawn().context("starting debugfs")?;
        let mut out = child.stdout.take().context("debugfs has no output")?;
        let mut buffer = vec![0; 1 << 20];
        let mut copied = 0_u64;
        let outcome = loop {
            let read = match out.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(anyhow::Error::from(e)),
            };
            copied += read as u64;
            if copied > size {
                break Err(anyhow::anyhow!("it is longer than the disk says"));
            }
            if let Err(e) = to.write_all(&buffer[..read]) {
                break Err(e.into());
            }
        };
        child.kill().ok();
        child.wait().ok();
        outcome?;
        if copied != size {
            bail!("it is shorter than the disk says");
        }
        Ok(copied)
    }

    /// Puts `files` (Inbox path, open file, size) into the Inbox; returns
    /// how many. A file or folder sent under a name the Inbox has gets a
    /// number after it. `copied` hears of each part copied. When `stop`
    /// turns true the copy ends at the next part, the file under way and
    /// the ones after it are left out, and the error is [`Stopped`].
    pub fn put(
        &self,
        files: Vec<(String, File, u64)>,
        copied: &mut dyn FnMut(u64),
        stop: &AtomicBool,
    ) -> Result<usize> {
        if files.is_empty() {
            return Ok(0);
        }
        for (path, _, size) in &files {
            if !plain(path) || !path.split('/').all(nameable) || path.len() > MAX_PATH {
                bail!("{path} has a name the shared disk cannot take");
            }
            if *size > gse_protocol::agent::MAX_SENT_FILE {
                bail!("{path} is larger than a sandbox takes (64 GiB)");
            }
        }
        let facts = self.facts()?;
        if facts.block_size != BLOCK || facts.features.iter().any(|f| f == "metadata_csum") {
            bail!(
                "the sandbox changed how its shared disk is made, and the host cannot write \
                 to it; a reset makes a new one"
            );
        }
        let needed: u64 = files.iter().map(|(_, _, size)| size.div_ceil(BLOCK)).sum();
        // Folders and the blocks that hold extents take some too.
        if needed + needed / 1000 + 64 > facts.free_blocks {
            bail!(
                "the shared disk has {} MiB free and the files take {} MiB",
                (facts.free_blocks * BLOCK) >> 20,
                (needed * BLOCK) >> 20
            );
        }
        let planned = self.plan(files)?;
        let layouts = match self.allocate(&planned) {
            Ok(layouts) => layouts,
            Err(e) => {
                self.remove_planned(&planned);
                return Err(e);
            }
        };
        let count = planned.len();
        let mut done = 0;
        let outcome = (|| -> Result<()> {
            for (file, layout) in planned.iter().zip(&layouts) {
                self.fill(file, layout, facts.blocks, copied, stop)
                    .with_context(|| format!("copying {}", file.path))?;
                done += 1;
            }
            self.disk.sync_all()?;
            Ok(())
        })();
        if let Err(e) = outcome {
            self.remove_planned(&planned[done..]);
            let stopped = e.downcast_ref::<io::Error>().is_some_and(is_stopped);
            return Err(if stopped {
                Stopped { copied: done }.into()
            } else {
                e
            });
        }
        Ok(count)
    }

    /// Where each of `files` goes on the disk: under its own name in the
    /// Inbox, or a numbered one when the Inbox has that name already.
    fn plan(&self, files: Vec<(String, File, u64)>) -> Result<Vec<Planned>> {
        let listing = self
            .debugfs(false, &[format!("ls -p {}", quoted(&format!("/{INBOX}")))])?
            .remove(0);
        let mut taken: HashSet<String> = parse_listing(&listing)
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        let mut renamed: HashMap<String, String> = HashMap::new();
        let mut planned = Vec::new();
        for (path, from, size) in files {
            let (top, rest) = match path.split_once('/') {
                Some((top, rest)) => (top, Some(rest)),
                None => (path.as_str(), None),
            };
            let name = if let Some(name) = renamed.get(top) {
                name.clone()
            } else {
                let name = (0..1000)
                    .map(|n| numbered(top, n))
                    .find(|candidate| !taken.contains(candidate))
                    .with_context(|| format!("the Inbox has too many of the name {top}"))?;
                taken.insert(name.clone());
                renamed.insert(top.to_owned(), name.clone());
                name
            };
            let executable = from.metadata()?.mode() & 0o100 != 0
                || path.to_ascii_lowercase().ends_with(".appimage");
            planned.push(Planned {
                path: match rest {
                    Some(rest) => format!("/{INBOX}/{name}/{rest}"),
                    None => format!("/{INBOX}/{name}"),
                },
                size,
                executable,
                from,
            });
        }
        Ok(planned)
    }

    /// Makes the folders and the files of `planned`, each file with all its
    /// blocks allocated; returns where each one's blocks are.
    fn allocate(&self, planned: &[Planned]) -> Result<Vec<Layout>> {
        let mut folders = BTreeSet::new();
        for file in planned {
            let mut folder = file.path.as_str();
            while let Some((parent, _)) = folder.rsplit_once('/') {
                if parent.is_empty() {
                    break;
                }
                folders.insert(parent.to_owned());
                folder = parent;
            }
        }
        // A folder sorts before what is in it.
        let mut commands: Vec<String> = folders
            .iter()
            .map(|folder| format!("mkdir {}", quoted(folder)))
            .collect();
        let folders_made = commands.len();
        for file in planned {
            let at = quoted(&file.path);
            let mode = if file.executable {
                "0100755"
            } else {
                "0100644"
            };
            commands.push(format!("write /dev/null {at}"));
            commands.push(format!("sif {at} mode {mode}"));
            commands.push(format!("sif {at} size {}", file.size));
            // An empty file has no block to allocate; the command then
            // only prints the file as it is.
            commands.push(match file.size.div_ceil(BLOCK) {
                0 => format!("stat {at}"),
                blocks => format!("fallocate {at} 0 {}", blocks - 1),
            });
            commands.push(format!("dump_extents {at}"));
            commands.push(format!("imap {at}"));
        }
        let outputs = self.debugfs(true, &commands)?;
        let mut layouts = Vec::new();
        for (file, output) in planned.iter().zip(outputs[folders_made..].chunks(6)) {
            let mut layout = parse_extents(&output[4]);
            let blocks = file.size.div_ceil(BLOCK);
            let mut next = 0;
            for extent in &layout.extents {
                if extent.logical != next || extent.len == 0 {
                    break;
                }
                next += extent.len;
            }
            if next != blocks {
                let said = output[..4].concat();
                if said.contains("allocate") || said.contains("No free") || said.contains("space") {
                    bail!("the shared disk is full");
                }
                bail!(
                    "{} could not be made on the shared disk: {}",
                    file.path,
                    said.lines().last().unwrap_or("debugfs said nothing").trim()
                );
            }
            if blocks > 0 && layout.leaves.is_empty() {
                let inode = parse_imap(&output[5])
                    .with_context(|| format!("{} is nowhere on the shared disk", file.path))?;
                layout.leaves.push(inode + INODE_EXTENTS);
            } else {
                for leaf in &mut layout.leaves {
                    *leaf *= BLOCK;
                }
            }
            layouts.push(layout);
        }
        if layouts.len() != planned.len() {
            bail!("debugfs broke off on the shared disk");
        }
        Ok(layouts)
    }

    /// Writes the bytes of `file` into the blocks `layout` names, which lie
    /// within the `blocks` the disk has.
    fn fill(
        &self,
        file: &Planned,
        layout: &Layout,
        blocks: u64,
        copied: &mut dyn FnMut(u64),
        stop: &AtomicBool,
    ) -> Result<()> {
        if let Some(outside) = layout
            .extents
            .iter()
            .find(|e| e.physical.saturating_add(e.len) > blocks)
            .map(|e| e.physical)
            .or_else(|| {
                layout
                    .leaves
                    .iter()
                    .find(|at| **at >= blocks * BLOCK)
                    .copied()
            })
        {
            bail!("the shared disk names a block outside itself ({outside})");
        }
        for leaf in &layout.leaves {
            mark_written(&self.disk, *leaf)?;
        }
        let mut from = Counted::new(&file.from, copied).stopping(stop);
        let mut buffer = vec![0; 1 << 20];
        let (mut left, mut unsynced) = (file.size, 0_u64);
        for extent in &layout.extents {
            let mut at = extent.physical * BLOCK;
            let mut room = extent.len * BLOCK;
            while room > 0 && left > 0 {
                let want = usize::try_from(room.min(left).min(buffer.len() as u64))?;
                from.read_exact(&mut buffer[..want]).map_err(|e| {
                    if e.kind() == io::ErrorKind::UnexpectedEof {
                        io::Error::other("it became shorter while it was copied")
                    } else {
                        e
                    }
                })?;
                // What a block holds past the file's end reads as zeros.
                let padded = want.next_multiple_of(usize::try_from(BLOCK)?);
                buffer[want..padded].fill(0);
                self.disk.write_all_at(&buffer[..padded], at)?;
                at += padded as u64;
                room -= padded as u64;
                left -= want as u64;
                unsynced += want as u64;
                if unsynced >= PACE {
                    self.disk.sync_data()?;
                    unsynced = 0;
                }
            }
        }
        Ok(())
    }

    /// Removes the files of `planned` that a put did not finish.
    fn remove_planned(&self, planned: &[Planned]) {
        let commands: Vec<String> = planned
            .iter()
            .map(|file| format!("rm {}", quoted(&file.path)))
            .collect();
        self.debugfs(true, &commands).ok();
    }

    /// Removes the files at `inbox` and `outbox`, paths below the Inbox and
    /// the Outbox, and the folders that leaves empty; returns how many
    /// files went.
    pub fn remove(&self, inbox: &[String], outbox: &[String]) -> Result<usize> {
        let mut files = Vec::new();
        let mut folders = BTreeSet::new();
        for (root, paths) in [(INBOX, inbox), (OUTBOX, outbox)] {
            for path in paths {
                if !plain(path) || !path.split('/').all(nameable) || path.len() > MAX_PATH {
                    bail!("{path} is no path on the shared disk");
                }
                files.push(format!("rm {}", quoted(&format!("/{root}/{path}"))));
                let mut folder = path.as_str();
                while let Some((parent, _)) = folder.rsplit_once('/') {
                    folders.insert((
                        std::cmp::Reverse(parent.matches('/').count()),
                        format!("/{root}/{parent}"),
                    ));
                    folder = parent;
                }
            }
        }
        let count = files.len();
        // The deepest folders first; one that still holds something stays.
        files.extend(
            folders
                .iter()
                .map(|(_, folder)| format!("rmdir {}", quoted(folder))),
        );
        let outputs = self.debugfs(true, &files)?;
        self.disk.sync_all()?;
        Ok(outputs[..count]
            .iter()
            .filter(|said| said.trim().is_empty())
            .count())
    }
}

/// The Outbox of a shared disk, as a take reads it.
pub struct Outbox<'a> {
    share: &'a Share,
    /// The inode and the size of each file, by its path.
    files: HashMap<String, (u64, u64)>,
}

impl Outbox<'_> {
    /// Its files, by path.
    pub fn files(&self) -> Vec<GuestFile> {
        let mut files: Vec<GuestFile> = self
            .files
            .iter()
            .map(|(path, (_, size))| GuestFile {
                path: path.clone(),
                size: *size,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
    }
}

impl Source for Outbox<'_> {
    fn get(&mut self, path: &str, to: &mut dyn io::Write, limit: u64) -> Result<u64> {
        let (inode, size) = *self
            .files
            .get(path)
            .with_context(|| format!("{path} is not in the Outbox"))?;
        if size > limit {
            bail!("{path} is larger than allowed");
        }
        self.share.read(inode, size, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(dir: &Path) -> Tools {
        Tools {
            ids: None,
            scratch: dir.to_owned(),
        }
    }

    fn share(dir: &Path, size: u64) -> Share {
        Share::open_sized(dir, tools(dir), size).unwrap()
    }

    /// A file of `size` bytes that repeat no sooner than every 251.
    fn source(dir: &Path, name: &str, size: usize) -> (File, Vec<u8>) {
        let bytes: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let path = dir.join(name);
        fs::write(&path, &bytes).unwrap();
        (File::open(path).unwrap(), bytes)
    }

    fn read_back(share: &Share, root: &str, path: &str) -> Vec<u8> {
        let found = share
            .walk(root)
            .unwrap()
            .into_iter()
            .find(|f| f.path == path)
            .unwrap();
        let mut bytes = Vec::new();
        share.read(found.inode, found.size, &mut bytes).unwrap();
        bytes
    }

    /// Whether `e2fsck` finds the file system whole.
    fn sound(share: &Share) -> bool {
        let mut e2fsck = share.tools.command("e2fsck", &share.disk).unwrap();
        e2fsck.args(["-f", "-n", DISK]);
        run(e2fsck, TOOL_TIMEOUT).unwrap().0 == 0
    }

    #[test]
    fn extents_read_from_every_shape_debugfs_prints() {
        let layout = parse_extents(
            "Level Entries           Logical            Physical Length Flags\n \
             0/ 1   1/  1       0 - 1048575  3377472            1048576\n \
             1/ 1   1/ 33       0 -   32766  3213637 -  3246403  32767 Uninit\n \
             1/ 1  33/340   32767 -   32767  3246404 -  3246404      1 Uninit\n",
        );
        assert_eq!(layout.leaves, [3_377_472]);
        assert_eq!(
            layout.extents,
            [
                Extent {
                    logical: 0,
                    physical: 3_213_637,
                    len: 32767
                },
                Extent {
                    logical: 32767,
                    physical: 3_246_404,
                    len: 1
                }
            ]
        );
        let inline = parse_extents(
            "Level Entries       Logical            Physical Length Flags\n \
             0/ 0   1/  2     0 -  1220  1081521 -  1082741   1221\n \
             0/ 0   2/  2  1221          1090000               1 Uninit\n",
        );
        assert_eq!(inline.leaves, [] as [u64; 0]);
        assert_eq!(inline.extents.len(), 2);
        assert_eq!(
            inline.extents[1],
            Extent {
                logical: 1221,
                physical: 1_090_000,
                len: 1
            }
        );
        assert_eq!(
            parse_imap("Inode 13 is part of block group 0\n\tlocated at block 1059, offset 0x0c00"),
            Some(1059 * 4096 + 0xc00)
        );
    }

    #[test]
    fn a_listing_keeps_only_names_a_path_can_hold() {
        let listed = parse_listing(
            "/2/040755/1001/1001/.//\n/2/040755/1001/1001/..//\n\
             /13/100644/0/0/save 1.dat/4096/\n/14/040755/0/0/Game//\n\
             /15/120777/0/0/link/7/\ngarbage\n/16/100644/0/0/a/b/3/\n",
        );
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].name, "save 1.dat");
        assert!(listed[0].is_file() && listed[0].size == 4096);
        assert!(listed[1].is_folder());
        assert!(!listed[2].is_file() && !listed[2].is_folder());
    }

    #[test]
    fn files_put_on_the_disk_read_back_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 256 << 20);
        let (small, small_bytes) = source(dir.path(), "small", 5000);
        let (exact, exact_bytes) = source(dir.path(), "exact", 8192);
        let (large, large_bytes) = source(dir.path(), "large", (9 << 20) + 17);
        let (empty, _) = source(dir.path(), "empty", 0);
        let mut copied = 0;
        let put = share
            .put(
                vec![
                    (
                        "Game/Data/large.bin".into(),
                        large,
                        large_bytes.len() as u64,
                    ),
                    ("Game/read \"me\".txt".into(), small, 5000),
                    ("exact.bin".into(), exact, 8192),
                    ("empty".into(), empty, 0),
                ],
                &mut |n| copied += n,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(put, 4);
        assert_eq!(copied, large_bytes.len() as u64 + 5000 + 8192);
        assert!(sound(&share));
        let files = share.files().unwrap();
        assert_eq!(
            files
                .inbox
                .iter()
                .map(|f| (f.path.as_str(), f.size))
                .collect::<Vec<_>>(),
            [
                ("Game/Data/large.bin", large_bytes.len() as u64),
                ("Game/read \"me\".txt", 5000),
                ("empty", 0),
                ("exact.bin", 8192),
            ]
        );
        assert_eq!(files.outbox, []);
        assert_eq!(read_back(&share, INBOX, "Game/Data/large.bin"), large_bytes);
        assert_eq!(
            read_back(&share, INBOX, "Game/read \"me\".txt"),
            small_bytes
        );
        assert_eq!(read_back(&share, INBOX, "exact.bin"), exact_bytes);
        assert_eq!(read_back(&share, INBOX, "empty"), b"");
    }

    #[test]
    fn a_name_the_inbox_has_gets_a_number() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 64 << 20);
        let put = |paths: &[&str]| {
            let files = paths
                .iter()
                .map(|path| ((*path).to_owned(), source(dir.path(), "src", 10).0, 10))
                .collect();
            share
                .put(files, &mut |_| {}, &AtomicBool::new(false))
                .unwrap();
        };
        put(&["save.dat", "Game/a", "Game/b"]);
        put(&["save.dat", "Game/a"]);
        let paths: Vec<String> = share
            .files()
            .unwrap()
            .inbox
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(
            paths,
            ["Game (1)/a", "Game/a", "Game/b", "save (1).dat", "save.dat"]
        );
    }

    #[test]
    fn removed_files_take_their_empty_folders_along() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 64 << 20);
        let file = || source(dir.path(), "src", 4097).0;
        share
            .put(
                vec![
                    ("Game/Data/a".into(), file(), 4097),
                    ("Game/b".into(), file(), 4097),
                    ("c".into(), file(), 4097),
                ],
                &mut |_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(
            share
                .remove(&["Game/Data/a".into(), "nothing".into()], &[])
                .unwrap(),
            1
        );
        let left: Vec<String> = share
            .files()
            .unwrap()
            .inbox
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(left, ["Game/b", "c"]);
        let folders = share
            .debugfs(false, &[format!("ls -p \"/{INBOX}/Game\"")])
            .unwrap()
            .remove(0);
        assert!(!folders.contains("Data"));
        assert!(share.remove(&["../x".into()], &[]).is_err());
        assert!(sound(&share));
    }

    #[test]
    fn a_stopped_put_keeps_whole_files_and_drops_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 64 << 20);
        let size = 3 << 20;
        let file = || source(dir.path(), "src", size).0;
        let stop = AtomicBool::new(false);
        let mut seen = 0;
        let error = share
            .put(
                vec![
                    ("one.bin".into(), file(), size as u64),
                    ("two.bin".into(), file(), size as u64),
                    ("three.bin".into(), file(), size as u64),
                ],
                &mut |n| {
                    seen += n;
                    if seen > 4 << 20 {
                        stop.store(true, Ordering::SeqCst);
                    }
                },
                &stop,
            )
            .unwrap_err();
        assert_eq!(error.downcast_ref::<Stopped>().unwrap().copied, 1);
        let left = share.files().unwrap().inbox;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, "one.bin");
        assert!(sound(&share));
    }

    #[test]
    fn a_full_disk_takes_nothing_of_a_put() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 16 << 20);
        let size = 32 << 20;
        let error = share
            .put(
                vec![(
                    "big.bin".into(),
                    source(dir.path(), "src", size).0,
                    size as u64,
                )],
                &mut |_| {},
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("free"));
        assert_eq!(share.files().unwrap().inbox, []);
    }

    #[test]
    fn the_outbox_hands_out_what_the_guest_put_there() {
        let dir = tempfile::tempdir().unwrap();
        let share = share(dir.path(), 64 << 20);
        let saved = dir.path().join("save.dat");
        fs::write(&saved, b"progress").unwrap();
        // The guest's side of it: a file in the Outbox.
        share
            .debugfs(
                true,
                &[
                    format!("mkdir /{OUTBOX}"),
                    format!("mkdir /{OUTBOX}/Saves"),
                    format!("write {} /{OUTBOX}/Saves/save.dat", saved.display()),
                ],
            )
            .unwrap();
        let mut outbox = share.outbox().unwrap();
        assert_eq!(
            outbox.files(),
            [GuestFile {
                path: "Saves/save.dat".into(),
                size: 8
            }]
        );
        let mut bytes = Vec::new();
        assert_eq!(outbox.get("Saves/save.dat", &mut bytes, 100).unwrap(), 8);
        assert_eq!(bytes, b"progress");
        assert!(outbox.get("Saves/save.dat", &mut Vec::new(), 4).is_err());
        assert!(outbox.get("other", &mut Vec::new(), 100).is_err());
        assert_eq!(share.remove(&[], &["Saves/save.dat".into()]).unwrap(), 1);
        assert_eq!(share.files().unwrap().outbox, []);
    }

    /// Writes 600 MiB: enough extents that they no longer fit in the inode.
    #[test]
    #[ignore = "writes 600 MiB"]
    fn a_file_of_many_extents_reads_back_as_it_was() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let share = share(dir.path(), 2 << 30);
        let (large, bytes) = source(dir.path(), "large", (600 << 20) + 1);
        share
            .put(
                vec![("large.bin".into(), large, bytes.len() as u64)],
                &mut |_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(sound(&share));
        assert_eq!(
            read_back(&share, INBOX, "large.bin"),
            bytes,
            "the bytes differ"
        );
    }
}
