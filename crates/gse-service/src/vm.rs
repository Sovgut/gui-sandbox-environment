//! Running an environment VM: hand the GPU over, run QEMU until the guest
//! powers off or the host stops it, and give the GPU back whatever happened.
//!
//! The host stops an environment by killing QEMU, never by asking the guest:
//! whatever runs inside could ignore or delay a power-down request. The guest
//! loses what it had not written yet, as on a power cut; a clean shutdown is
//! started from inside the environment.

use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gse_host::Root;
use gse_host::pci::PciAddress;
use gse_host::vm::{GuestCpu, Network, OVMF_VARS_TEMPLATE, Screen, VmSpec};
use gse_protocol::Stage;
use tracing::{error, info, warn};

use crate::{STATE_DIR, gpu, net, nocow, state_path};

/// Held for as long as a VM runs. Every VM, an environment or an image
/// build, shares the one environment network ruleset and the host's memory,
/// so a second one is refused rather than started beside it.
pub struct RunLock(#[allow(dead_code)] fs::File);

/// Takes the run lock, or fails if another VM is running.
pub fn lock() -> Result<RunLock> {
    fs::create_dir_all(STATE_DIR)?;
    let path = state_path("vm.lock");
    let file = fs::File::create(&path).with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(RunLock(file)),
        Err(fs::TryLockError::WouldBlock) => bail!("another environment or image build is running"),
        Err(fs::TryLockError::Error(e)) => Err(e).context("locking"),
    }
}

/// The user an environment runs for: QEMU drops to this account, and the
/// screen memory, the input socket and the sound go to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub name: String,
}

impl Owner {
    pub fn from_uid(uid: u32) -> Result<Self> {
        let output = Command::new("id")
            .args(["-nu", &uid.to_string()])
            .output()?;
        if !output.status.success() {
            bail!("no account with uid {uid}");
        }
        Ok(Self {
            uid,
            name: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        })
    }

    /// The user who ran sudo or pkexec.
    pub fn invoking() -> Option<Self> {
        let uid = std::env::var("PKEXEC_UID")
            .or_else(|_| std::env::var("SUDO_UID"))
            .ok()?
            .parse()
            .ok()?;
        Self::from_uid(uid).ok()
    }
}

/// What to run.
#[derive(Debug, Clone)]
pub struct Launch {
    pub name: String,
    pub disk: PathBuf,
    pub read_only_disks: Vec<PathBuf>,
    /// The shared disk (see `VmSpec::share_disk`).
    pub share_disk: Option<PathBuf>,
    /// The host devices it takes, beyond the defaults.
    pub devices: gse_protocol::Devices,
    pub gpu: PciAddress,
    pub memory_mib: u32,
    pub cpus: u16,
    pub internet: bool,
    /// The mode of the environment screen shown on the host.
    pub screen_mode: String,
    /// The `fw_cfg` item `opt/gse/gpu-driver` (see
    /// `gse_host::vm::VmSpec::gpu_driver`).
    pub gpu_driver: Option<String>,
    pub owner: Owner,
    /// Development only: forward 127.0.0.1:PORT to the guest's SSH port.
    pub dev_ssh_port: Option<u16>,
    /// Development only: an emulated display on VNC 127.0.0.1:5900+N.
    pub dev_vnc: Option<u16>,
    /// The host user's keyboard layouts, which the guest takes.
    pub keyboard: Option<gse_protocol::Keyboard>,
    /// Raised when the user asks to leave by the keyboard (one GPU); the
    /// service then stops the environment once its guest wrote its shared
    /// disk out. Without it the keys stop the environment at once.
    pub leave: Option<std::sync::Arc<AtomicBool>>,
}

impl Launch {
    /// The environment screen memory, readable by the owner only.
    #[must_use]
    pub fn screen_memory(&self) -> PathBuf {
        PathBuf::from(format!("/dev/shm/gse-{}.screen", self.name))
    }

    /// QEMU's input socket, handed to the owner.
    #[must_use]
    pub fn input_socket(&self) -> PathBuf {
        state_path(&format!("{}.input", self.name))
    }

    /// The guest agent's port, which only the service talks to.
    #[must_use]
    pub fn agent_socket(&self) -> PathBuf {
        agent_socket(&self.name)
    }
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// The GPU to hand to the VM.
    #[arg(long)]
    gpu: PciAddress,
    /// The VM's disk. Its directory names the VM and holds the firmware
    /// variables and the serial log.
    disk: PathBuf,
    /// An extra raw disk attached read-only, such as a cloud-init seed.
    #[arg(long)]
    read_only_disk: Vec<PathBuf>,
    #[arg(long, default_value_t = 12288)]
    memory_mib: u32,
    #[arg(long, default_value_t = 8)]
    cpus: u16,
    /// Development only: forward 127.0.0.1:PORT on the host to the guest's
    /// SSH port.
    #[arg(long, value_name = "PORT")]
    dev_ssh_port: Option<u16>,
    /// Start with the internet off; `net internet on` turns it on while the
    /// environment runs.
    #[arg(long)]
    offline: bool,
    /// Development only: an emulated display on VNC 127.0.0.1:5900+N.
    #[arg(long, value_name = "N")]
    dev_vnc: Option<u16>,
    /// The mode of the environment screen shown on the host.
    #[arg(long, default_value = "2560x1440@60")]
    screen_mode: String,
}

/// `vm run`: launches the environment whose disk is given, for the user who
/// ran sudo or pkexec, until it powers off or `stop` is set.
pub fn run(root: &Root, args: &RunArgs, stop: &AtomicBool, dry_run: bool) -> Result<()> {
    let disk =
        fs::canonicalize(&args.disk).with_context(|| format!("disk {}", args.disk.display()))?;
    let dir = disk.parent().context("disk has no directory")?;
    let launch = Launch {
        name: dir.file_name().map_or_else(
            || "environment".into(),
            |n| n.to_string_lossy().into_owned(),
        ),
        disk: disk.clone(),
        read_only_disks: args
            .read_only_disk
            .iter()
            .map(|p| fs::canonicalize(p).with_context(|| format!("disk {}", p.display())))
            .collect::<Result<Vec<_>>>()?,
        share_disk: None,
        devices: gse_protocol::Devices::default(),
        gpu: args.gpu,
        memory_mib: args.memory_mib,
        cpus: args.cpus,
        internet: !args.offline,
        screen_mode: args.screen_mode.clone(),
        gpu_driver: crate::gpu::guest_driver_item(&Root::system(), args.gpu, None),
        owner: Owner::invoking().context("run this through sudo or pkexec")?,
        dev_ssh_port: args.dev_ssh_port,
        dev_vnc: args.dev_vnc,
        keyboard: None,
        leave: None,
    };
    launch_environment(root, &launch, stop, &mut |_| {}, dry_run)
}

/// Runs `launch` until the guest powers off or `stop` is set, reporting each
/// stage to `progress` as it is reached.
#[allow(clippy::too_many_lines)] // one launch, from the GPU's hand-over to its return
pub fn launch_environment(
    root: &Root,
    launch: &Launch,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Stage),
    dry_run: bool,
) -> Result<()> {
    progress(Stage::Preparing);
    info!("environment {}: preparing", launch.name);
    let dir = launch.disk.parent().context("disk has no directory")?;
    let _lock = if dry_run { None } else { Some(lock()?) };
    let screen = launch.screen_memory();
    if !dry_run {
        create_screen(&screen, launch.owner.uid)?;
    }
    progress(Stage::SwitchingGpu);
    let (attached, moved) = match gpu::attach(root, launch.gpu, launch.devices.board_sound, dry_run)
    {
        Ok(attached) => attached,
        Err(e) => {
            fs::remove_file(&screen).ok();
            return Err(e);
        }
    };
    let (console, journal) = if dry_run {
        (dir.join("console.log"), dir.join("guest.log"))
    } else {
        crate::logs::start_environment_logs(dir, launch.owner.uid)?
    };
    // With one GPU the environment drives the monitor itself and takes the
    // host's keyboards and mice: the host session, and the app with it, is
    // gone until the environment stops.
    let single = gse_host::plan::Mode::for_gpu(&attached) == gse_host::plan::Mode::Single;
    let (usb, host_input) = guest_devices(root, &launch.name, &launch.devices, single, dry_run);
    // The guest reads the layouts from fw_cfg; a file keeps QEMU's option
    // parser away from their commas.
    let keyboard = launch.keyboard.as_ref().map(|keyboard| {
        let path = dir.join("keyboard");
        if !dry_run {
            fs::write(&path, keyboard.to_guest_text()).ok();
        }
        path
    });
    let home = Some(dir.join("home.qcow2")).filter(|home| home.exists());
    let direct_io = nocow::is_set(&launch.disk)
        && home.as_deref().is_none_or(nocow::is_set)
        && launch.share_disk.as_deref().is_none_or(nocow::is_set);
    let guest_program = guest_program_disk(dir, dry_run);
    let cpu = host_cpu();
    // The GPU's own functions stay for the whole run; a sound card of the
    // board goes behind a port it can be unplugged from.
    let (passthrough, unpluggable): (Vec<PciAddress>, Vec<PciAddress>) = moved
        .iter()
        .partition(|f| attached.functions.iter().any(|g| g.address == **f));
    let spec_for = |socket: PathBuf| VmSpec {
        name: launch.name.clone(),
        disk: launch.disk.clone(),
        home_disk: home.clone(),
        read_only_disks: launch.read_only_disks.clone(),
        share_disk: launch.share_disk.clone(),
        firmware_vars: dir.join("OVMF_VARS.qcow2"),
        memory_mib: launch.memory_mib,
        cpus: guest_cpus(launch.cpus, &cpu),
        cpu: cpu.clone(),
        passthrough: passthrough.clone(),
        unpluggable: unpluggable.clone(),
        network: Network::Passt { socket },
        vnc_display: launch.dev_vnc,
        screen: (!single).then(|| Screen {
            memory: screen.clone(),
            mode: launch.screen_mode.clone(),
            sound_server: PathBuf::from(format!("/run/user/{}/pulse/native", launch.owner.uid)),
        }),
        host_input: host_input.clone(),
        usb: usb.clone(),
        qmp_object: qemu_has_qmp_object(),
        keyboard: keyboard.clone(),
        input_socket: Some(launch.input_socket()),
        agent_socket: Some(launch.agent_socket()),
        monitor_socket: state_path(&format!("{}.monitor", launch.name)),
        serial_log: console.clone(),
        journal_log: Some(journal.clone()),
        run_as: Some(launch.owner.name.clone()),
        direct_io,
        guest_program: guest_program.clone(),
        image_build: false,
        gpu_driver: launch.gpu_driver.clone(),
    };

    let outcome = if dry_run {
        net::apply(launch.internet, true)?;
        let spec = spec_for(PathBuf::from(net::SOCKET_DIR).join(format!("{}.passt", launch.name)));
        info!("dry run: {}", spec.command_line().join(" "));
        Ok(())
    } else {
        let mut watch = Watch {
            owner: (!single).then_some(launch.owner.uid),
            progress,
            exit_keys: host_input.iter().map(|i| i.device.clone()).collect(),
            leave: launch.leave.as_deref(),
        };
        run_networked(
            &launch.name,
            launch.internet,
            launch.dev_ssh_port,
            stop,
            &mut watch,
            spec_for,
        )
    };
    if !dry_run {
        give_back_usb(root, &launch.name, usb.iter().map(|d| d.name.as_str()));
    }
    let returned = gpu::detach(root, attached.display().address, dry_run);
    if let Err(e) = &returned {
        error!("returning the GPU failed: {e:#}");
    }
    fs::remove_file(&screen).ok();
    outcome.and(returned)
}

/// The USB devices the environment `name` takes, as its `devices` choose,
/// and on a single-GPU machine the keyboards and mice, which it takes
/// there as well.
fn guest_devices(
    root: &Root,
    name: &str,
    devices: &gse_protocol::Devices,
    single: bool,
    dry_run: bool,
) -> (Vec<gse_host::usb::UsbDevice>, Vec<gse_host::vm::HostInput>) {
    let usb = guest_usb(root, name, devices, single, dry_run);
    let input = if single {
        single_gpu_input(&usb)
    } else {
        Vec::new()
    };
    (usb, input)
}

/// The host's keyboards and mice, which a single-GPU environment takes,
/// but for those of the USB devices in `usb`, which leave the host whole.
fn single_gpu_input(usb: &[gse_host::usb::UsbDevice]) -> Vec<gse_host::vm::HostInput> {
    let mut found = crate::hostinput::discover();
    found.retain(|input| {
        !usb.iter()
            .any(|d| d.events.iter().any(|e| Path::new(e) == input.device))
    });
    info!(
        "single GPU: the environment drives the monitor and takes {}",
        found
            .iter()
            .map(|i| i.device.display().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    found
}

/// The USB devices an environment takes (see `gse_host::usb`), when this
/// QEMU can take them. Their names wait in a state file while they are
/// away, so a service that dies meanwhile gives them back when it starts
/// again ([`recover`]).
fn guest_usb(
    root: &Root,
    name: &str,
    devices: &gse_protocol::Devices,
    single: bool,
    dry_run: bool,
) -> Vec<gse_host::usb::UsbDevice> {
    let found = gse_host::usb::for_guest(root, devices, single);
    if found.is_empty() {
        return found;
    }
    let labels = found
        .iter()
        .map(|d| format!("{} ({})", d.label, d.name))
        .collect::<Vec<_>>()
        .join(", ");
    if !qemu_has_device("usb-host") {
        warn!(
            "QEMU cannot take USB devices (qemu-device-usb-host is missing), so {labels} stay with the host"
        );
        return Vec::new();
    }
    info!("the environment takes the USB devices {labels}");
    if !dry_run {
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        fs::write(usb_state_file(name), names.join("\n")).ok();
    }
    found
}

fn usb_state_file(name: &str) -> PathBuf {
    state_path(&format!("{name}.usb"))
}

/// Gives the USB devices `names` back to the host's drivers, after the
/// environment `name` had them.
fn give_back_usb<'a>(root: &Root, name: &str, names: impl Iterator<Item = &'a str>) {
    for device in names {
        match gse_host::usb::give_back(root, device) {
            Ok(()) => info!("USB device {device} is back with the host"),
            Err(e) => warn!("giving USB device {device} back: {e}"),
        }
    }
    fs::remove_file(usb_state_file(name)).ok();
}

/// Whether the installed QEMU has the device `device`, by its own list of
/// devices, which is asked once.
pub(crate) fn qemu_has_device(device: &str) -> bool {
    static DEVICES: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DEVICES
        .get_or_init(|| {
            Command::new(gse_host::vm::QEMU)
                .args(["-device", "help"])
                .stdin(Stdio::null())
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default()
        })
        .contains(&format!("name \"{device}\""))
}

/// Whether the installed QEMU has the `monitor-qmp` object, by its own
/// list of object types; asked once.
fn qemu_has_qmp_object() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        let found = Command::new(gse_host::vm::QEMU)
            .args(["-object", "help"])
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|line| line.trim() == "monitor-qmp")
            });
        info!(
            "QEMU {} the monitor-qmp object",
            if found { "has" } else { "lacks" }
        );
        found
    })
}

/// Where the pid of the VM `name`'s QEMU is kept while it runs.
/// The guest agent's port of the environment `name`.
pub fn agent_socket(name: &str) -> PathBuf {
    state_path(&format!("{name}.agent"))
}

fn qemu_pid_file(name: &str) -> PathBuf {
    state_path(&format!("{name}.qemu-pid"))
}

/// Cleans up after a service that died while a VM ran: kills the QEMU it
/// left behind, returns every GPU it had handed over, and removes the
/// network rules, screen memory and sockets. Run before serving anything.
pub fn recover(root: &Root) {
    let Ok(entries) = fs::read_dir(STATE_DIR) else {
        return;
    };
    let mut found = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = file.strip_suffix(".qemu-pid") {
            found = true;
            if let Some(pid) = fs::read_to_string(&path)
                .ok()
                .and_then(|p| p.trim().parse::<i32>().ok())
            {
                kill_qemu(name, pid);
            }
            fs::remove_file(&path).ok();
        } else if let Some(name) = file.strip_suffix(".usb") {
            warn!("giving back the USB devices a previous service left with {name}");
            let names = fs::read_to_string(&path).unwrap_or_default();
            give_back_usb(root, name, names.lines().filter(|l| !l.is_empty()));
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("input" | "monitor")
        ) {
            fs::remove_file(&path).ok();
        }
    }
    for gpu in gpu::handed_over() {
        found = true;
        warn!("returning {gpu}, which a previous service left on vfio-pci");
        if let Err(e) = gpu::detach(root, gpu, false) {
            error!("returning {gpu} failed: {e:#}");
        }
    }
    if found {
        net::remove(false).ok();
    }
    for entry in fs::read_dir("/dev/shm").into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.starts_with("gse-") && file.ends_with(".screen") {
            fs::remove_file(entry.path()).ok();
        }
    }
}

/// Kills the QEMU of the VM `name` if `pid` is still that process, and waits
/// for it to go.
fn kill_qemu(name: &str, pid: i32) {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let is_it = cmdline.split(|&b| b == 0).any(|arg| arg == name.as_bytes())
        && cmdline.windows(11).any(|w| w == b"qemu-system");
    if !is_it {
        return;
    }
    warn!("stopping the QEMU of {name} (pid {pid}), left by a previous service");
    let Some(process) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    rustix::process::kill_process(process, rustix::process::Signal::KILL).ok();
    for _ in 0..50 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        sleep(Duration::from_millis(100));
    }
}

/// What a running VM reports back: its input socket goes to `owner`, and
/// [`Stage::Booting`] and [`Stage::Ready`] go to `progress`.
pub struct Watch<'a> {
    pub owner: Option<u32>,
    pub progress: &'a mut dyn FnMut(Stage),
    /// Host keyboards and mice the VM grabbed; an event from one of them
    /// stops it (see [`crate::hostinput`]).
    pub exit_keys: Vec<PathBuf>,
    /// See [`Launch::leave`].
    pub leave: Option<&'a AtomicBool>,
}

/// The line the guest writes to its serial console once its desktop is up.
const READY: &[u8] = b"GSE-READY";

/// Watches a VM's serial log for [`READY`].
struct ReadyWatch {
    log: PathBuf,
    seen: bool,
    read: u64,
}

impl ReadyWatch {
    fn new(log: &Path) -> Self {
        Self {
            log: log.to_owned(),
            seen: false,
            read: 0,
        }
    }

    /// Whether the line has arrived.
    fn check_seen(&mut self) -> bool {
        self.seen || self.check()
    }

    /// Whether the line arrived since the last call; true once.
    fn check(&mut self) -> bool {
        use std::io::{Read as _, Seek as _, SeekFrom};
        if self.seen {
            return false;
        }
        let Ok(mut file) = fs::File::open(&self.log) else {
            return false;
        };
        // Re-read a little before the last end, so a marker split across two
        // reads is still found.
        let start = self.read.saturating_sub(READY.len() as u64);
        let mut tail = Vec::new();
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut tail).is_err() {
            return false;
        }
        self.read = start + tail.len() as u64;
        self.seen = tail.windows(READY.len()).any(|w| w == READY);
        self.seen
    }
}

/// Whether the VM's screen memory holds a frame, or it has none.
fn screen_shows(spec: &VmSpec) -> bool {
    let Some(screen) = &spec.screen else {
        return true;
    };
    fs::File::open(&screen.memory)
        .ok()
        .and_then(|file| gse_screen::Reader::new(&file).ok())
        .is_some_and(|reader| reader.published() > 0)
}

/// Gives `uid` the socket QEMU created, once it exists; their viewer sends
/// input through it.
fn hand_over(socket: &Path, uid: u32) -> bool {
    if !socket.exists() {
        return false;
    }
    std::os::unix::fs::chown(socket, Some(uid), Some(uid)).ok();
    info!("environment input: {}", socket.display());
    true
}

/// Creates the environment screen memory, readable only by `uid`: their
/// viewer shows it, and nobody else on the host may.
fn create_screen(path: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::remove_file(path).ok();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_len(gse_screen::SIZE as u64)?;
    std::os::unix::fs::fchown(&file, Some(uid), Some(uid))?;
    Ok(())
}

/// Brings up the environment network, runs the VM `spec_for` describes once
/// passt's socket exists, and takes the network down again. The caller holds
/// the [`lock`].
pub fn run_networked(
    name: &str,
    internet: bool,
    dev_ssh_port: Option<u16>,
    stop: &AtomicBool,
    watch: &mut Watch<'_>,
    spec_for: impl Fn(PathBuf) -> VmSpec,
) -> Result<()> {
    net::apply(internet, false)?;
    let outcome = net::start_passt(name, dev_ssh_port).and_then(|(passt, mut child)| {
        let outcome = run_qemu(&spec_for(passt.socket), stop, watch);
        // passt exits with its one guest; this only covers a QEMU that never
        // connected.
        child.kill().ok();
        child.wait().ok();
        outcome
    });
    if let Err(e) = net::remove(false) {
        error!("removing the environment network rules failed: {e:#}");
    }
    outcome
}

/// Waits for QEMU to exit, handing the input socket to its owner, reporting
/// readiness, capping the guest's logs and killing QEMU once `stop` is set.
fn wait_for_qemu(
    spec: &VmSpec,
    child: &mut std::process::Child,
    stop: &AtomicBool,
    watch: &mut Watch<'_>,
) -> Result<ExitStatus> {
    let mut stopped = false;
    let mut ready = ReadyWatch::new(&spec.serial_log);
    let mut ready_reported = false;
    let mut input_handed_over = spec.input_socket.is_none() || watch.owner.is_none();
    let mut turns: u32 = 0;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        turns = turns.wrapping_add(1);
        if turns.is_multiple_of(25) {
            for log in std::iter::once(&spec.serial_log).chain(&spec.journal_log) {
                crate::logs::cap(log, crate::logs::RUNNING_LIMIT);
            }
        }
        if !input_handed_over && let (Some(socket), Some(uid)) = (&spec.input_socket, watch.owner) {
            input_handed_over = hand_over(socket, uid);
        }
        // Image builds boot the same guest, whose desktop also reports
        // ready; only an environment's readiness means anything. With its
        // screen on the host, the environment is ready once the first frame
        // is there too, so the app never shows a ready but empty screen.
        if !spec.image_build && !ready_reported && ready.check_seen() && screen_shows(spec) {
            ready_reported = true;
            info!("environment is ready");
            (watch.progress)(Stage::Ready);
        }
        if !stopped && stop.load(Ordering::SeqCst) {
            unplug(spec);
            warn!("stopping QEMU");
            child.kill().ok();
            stopped = true;
        }
        // Fast until the owner has the input socket, so a client never
        // finds it still root's.
        sleep(Duration::from_millis(if input_handed_over {
            200
        } else {
            20
        }));
    }
}

fn run_qemu(spec: &VmSpec, stop: &AtomicBool, watch: &mut Watch<'_>) -> Result<()> {
    fs::create_dir_all(STATE_DIR)?;
    if !spec.firmware_vars.exists() {
        fs::copy(OVMF_VARS_TEMPLATE, &spec.firmware_vars)
            .with_context(|| format!("creating {}", spec.firmware_vars.display()))?;
    }
    fs::remove_file(&spec.monitor_socket).ok();
    for socket in spec.input_socket.iter().chain(&spec.agent_socket) {
        fs::remove_file(socket).ok();
    }

    let command_line = spec.command_line();
    info!("starting {}", command_line.join(" "));
    // VFIO pins all guest memory. QEMU runs in its own process group so a
    // Ctrl+C in the terminal reaches only this service, which then kills QEMU
    // and still gives the GPU back.
    let mut child = with_affinity(spec.cpu.affinity.as_deref(), || {
        Command::new("prlimit")
            .arg("--memlock=unlimited:unlimited")
            .arg("--")
            .args(&command_line)
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
    })
    .context("starting QEMU")?;
    // A service that dies leaves QEMU running in its own process group; the
    // next service finds it through this file (see `recover`).
    let pid_file = qemu_pid_file(&spec.name);
    fs::write(&pid_file, child.id().to_string()).ok();
    (watch.progress)(Stage::Booting);

    let exit_keys = watch.exit_keys.clone();
    let watch_leave = watch.leave;
    let watching = AtomicBool::new(false);
    let status = std::thread::scope(|scope| -> Result<ExitStatus> {
        if !exit_keys.is_empty() {
            scope.spawn(|| {
                crate::hostinput::watch_for_exit(&exit_keys, stop, &watching, watch_leave);
            });
        }
        let status = wait_for_qemu(spec, &mut child, stop, watch);
        watching.store(true, Ordering::SeqCst);
        status
    })?;
    let stopped = stop.load(Ordering::SeqCst);
    fs::remove_file(&pid_file).ok();
    fs::remove_file(&spec.monitor_socket).ok();
    for socket in spec.input_socket.iter().chain(&spec.agent_socket) {
        fs::remove_file(socket).ok();
    }
    info!("QEMU exited: {status}");
    if !status.success() && !stopped {
        bail!("QEMU exited with {status}");
    }
    Ok(())
}

/// The disk that hands the service's `gse-guest` to a start, written into
/// the environment's folder `dir`: the program from its first byte, padded
/// to whole sectors. None without a program, which only a broken install
/// lacks; the environment then keeps the one its image has.
fn guest_program_disk(dir: &Path, dry_run: bool) -> Option<gse_host::vm::GuestProgram> {
    use sha2::{Digest as _, Sha256};
    let program = crate::image::guest_program(None)
        .inspect_err(|e| warn!("no gse-guest to hand over: {e:#}"))
        .ok()?;
    let image = dir.join("guest-program.img");
    let mut padded = program.clone();
    padded.resize(program.len().div_ceil(512) * 512, 0);
    if !dry_run && let Err(e) = fs::write(&image, &padded) {
        warn!("writing {}: {e}", image.display());
        return None;
    }
    let sha256 = Sha256::digest(&program)
        .iter()
        .fold(String::new(), |mut hex, b| {
            use std::fmt::Write as _;
            write!(hex, "{b:02x}").ok();
            hex
        });
    Some(gse_host::vm::GuestProgram {
        image,
        size: program.len() as u64,
        sha256,
    })
}

/// How long the guest gets to let go of the devices [`unplug`] asks for.
const UNPLUG_WITHIN: Duration = Duration::from_secs(8);

/// Takes the unpluggable devices out of the running guest before QEMU is
/// killed, through QEMU's monitor: the guest's driver then stops each
/// device (an HD Audio controller halts its link and codecs), where a kill
/// leaves it running as the guest had it, and a device the host cannot
/// reset may then come back with a codec that no longer answers. A guest
/// that does not let go within [`UNPLUG_WITHIN`] is killed all the same.
fn unplug(spec: &VmSpec) {
    if spec.unpluggable.is_empty() {
        return;
    }
    let ids: Vec<String> = (0..spec.unpluggable.len())
        .map(gse_host::vm::unpluggable_id)
        .collect();
    let outcome = (|| -> Result<bool> {
        let mut monitor = Monitor::connect(&spec.monitor_socket)?;
        for id in &ids {
            monitor.command(&format!("device_del {id}"))?;
        }
        let until = std::time::Instant::now() + UNPLUG_WITHIN;
        loop {
            let left = monitor.command("qom-list /machine/peripheral")?;
            if !ids.iter().any(|id| left.contains(id.as_str())) {
                return Ok(true);
            }
            if std::time::Instant::now() >= until {
                return Ok(false);
            }
            sleep(Duration::from_millis(200));
        }
    })();
    match outcome {
        Ok(true) => info!("the guest let go of {}", ids.join(", ")),
        Ok(false) => warn!("the guest did not let go of {} in time", ids.join(", ")),
        Err(e) => warn!("unplugging {}: {e:#}", ids.join(", ")),
    }
}

/// QEMU's human monitor on its socket: a command goes in as a line, and
/// what it prints ends with the prompt.
struct Monitor {
    stream: std::os::unix::net::UnixStream,
}

impl Monitor {
    const PROMPT: &'static [u8] = b"(qemu) ";

    fn connect(socket: &Path) -> Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(socket)
            .with_context(|| format!("{}", socket.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut monitor = Self { stream };
        monitor.until_prompt()?;
        Ok(monitor)
    }

    /// Runs `command` and returns what it printed.
    fn command(&mut self, command: &str) -> Result<String> {
        use std::io::Write as _;
        self.stream.write_all(format!("{command}\n").as_bytes())?;
        self.until_prompt()
    }

    fn until_prompt(&mut self) -> Result<String> {
        use std::io::Read as _;
        let mut seen = Vec::new();
        let mut buffer = [0; 4096];
        while !seen.ends_with(Self::PROMPT) {
            let read = self.stream.read(&mut buffer).context("QEMU's monitor")?;
            if read == 0 {
                bail!("QEMU's monitor closed");
            }
            seen.extend_from_slice(&buffer[..read]);
            if seen.len() > 1 << 20 {
                bail!("QEMU's monitor said too much");
            }
        }
        Ok(String::from_utf8_lossy(&seen).into_owned())
    }
}

/// The guest CPU this host gives its VMs (see
/// `gse_host::hardware::Cpu::guest`); the plain host CPU when its CPUs
/// cannot be read.
pub fn host_cpu() -> GuestCpu {
    gse_host::hardware::Cpu::read(&Root::system()).map_or_else(
        |_| GuestCpu {
            model: "host".to_owned(),
            threads_per_core: 1,
            affinity: None,
        },
        |cpu| cpu.guest(),
    )
}

/// The CPUs a VM asking for `wanted` gets: no more than the host CPUs it
/// may run on.
fn guest_cpus(wanted: u16, cpu: &GuestCpu) -> u16 {
    cpu.affinity.as_ref().map_or(wanted, |cpus| {
        wanted.min(u16::try_from(cpus.len()).unwrap_or(u16::MAX).max(1))
    })
}

/// Runs `spawn` with this thread bound to `cpus`, which a process it starts
/// inherits, and binds the thread as it was afterwards.
fn with_affinity<T>(cpus: Option<&[u32]>, spawn: impl FnOnce() -> T) -> T {
    use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
    let Some(cpus) = cpus.filter(|c| !c.is_empty()) else {
        return spawn();
    };
    let before = sched_getaffinity(None).ok();
    let mut set = CpuSet::new();
    for cpu in cpus {
        set.set(*cpu as usize);
    }
    if let Err(e) = sched_setaffinity(None, &set) {
        tracing::warn!("binding QEMU to CPUs {cpus:?}: {e}");
    }
    let spawned = spawn();
    if let Some(before) = before {
        sched_setaffinity(None, &before).ok();
    }
    spawned
}
