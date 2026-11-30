//! A3197S HashThread.
//!
//! The chain is driven by a blocking worker on its own OS thread (the link
//! is strictly request/response and polled every few milliseconds). The
//! async [`A3197sThread`] handle forwards scheduler calls to it.
//!
//! Bring-up runs on the first task, in the order of Canaan's SDK
//! `asic_miner`: power, enumerate, configure, 4.8 Mbaud, PLL park, target,
//! RI low (work mode), PLL ramp, core reset, versions, work, nonce return.
//! Every chip then gets its own work (one extranonce each) in turn, and its
//! nonce FIFO is read before each new work.

use std::cmp::max;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use bitcoin::block::{Header as BlockHeader, Version};
use bitcoin::pow::{Target, Work};
use tokio::sync::{mpsc, oneshot};

use super::chain::{BAUD_HIGH, Chain, Link, RiPin};
use super::frame::BROADCAST;
use super::pll::{FREQ_INTERVAL, INIT_FREQ, PllConfig};
use super::work::{self, ChipWork, NonceRecord};
use crate::{
    asic::hash_thread::{
        HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus, Share,
    },
    job_source::{Extranonce, ExtranonceIter, MerkleRootKind},
    tracing::prelude::*,
    types::{Difficulty, HashRate},
};

/// Tag in `note[1]` of our work; nonces without it are ignored.
const JOB_TAG: u32 = 0x4d4a_0001;
/// Work records kept for matching nonces (several rounds of the chain).
const RING: usize = 1024;

/// Switches the hashboard supply. Implemented by the board.
pub trait ChainPower: Send {
    /// Bring the hashboard rail up. RI is already high (chips held).
    fn power_on(&mut self) -> Result<()>;
    fn power_off(&mut self) -> Result<()>;
}

/// Chain settings.
#[derive(Debug, Clone)]
pub struct A3197sConfig {
    /// Target PLL0 frequency, MHz.
    pub freq_mhz: u32,
    /// Chip nonce filter difficulty (health signal; scheduler filters further).
    pub chip_difficulty: u64,
    /// Refuse to mine with a different chip count, if set.
    pub expected_chips: Option<u32>,
    /// Time per 20 MHz PLL ramp step.
    pub ramp_step: Duration,
    /// Pause between chip visits (SDK `SCAN_CADENCE_MS`).
    pub cadence: Duration,
    /// Expected hashrate per chip per MHz (measured: ~1.24 GH/s/MHz).
    pub gh_per_chip_mhz: f64,
}

impl Default for A3197sConfig {
    fn default() -> Self {
        Self {
            freq_mhz: 300,
            chip_difficulty: 256,
            expected_chips: None,
            ramp_step: Duration::from_millis(500),
            cadence: Duration::from_millis(30),
            gh_per_chip_mhz: 1.24,
        }
    }
}

/// What the worker knows, shared with the board (fan control, safety, API).
#[derive(Debug, Clone, Default)]
pub struct ChainTelemetry {
    pub chips: u32,
    pub running: bool,
    pub freq_mhz: u32,
    /// Last PVT temperature of each chip, C.
    pub chip_temps: Vec<Option<f32>>,
    pub shares: u64,
    pub hw_errors: u64,
    pub link_errors: u64,
    /// Nonces for work no longer in the ring (dropped uncounted).
    pub stale_nonces: u64,
    /// Valid chip shares per chip, in chain order.
    pub chip_shares: Vec<u64>,
    /// Polling passes over the chain completed since bring-up.
    pub passes: u64,
    /// Pass of each chip's last answered nonce-FIFO read, in chain order.
    pub chip_answered: Vec<Option<u64>>,
}

impl ChainTelemetry {
    pub fn max_temp(&self) -> Option<f32> {
        self.chip_temps.iter().flatten().copied().reduce(f32::max)
    }

    /// Records a chip visit: whether the chip answered its nonce-FIFO
    /// read, and whether this visit completed a pass of the chain.
    fn record_visit(&mut self, chip: u16, answered: bool, pass_done: bool) {
        if answered && let Some(slot) = self.chip_answered.get_mut(chip as usize) {
            *slot = Some(self.passes);
        }
        if pass_done {
            self.passes += 1;
        }
    }
}

pub type SharedTelemetry = Arc<Mutex<ChainTelemetry>>;

/// Run-time control of a running chain, shared with the board.
///
/// The worker steps the chips toward `frequency` (one 20 MHz PLL step at a
/// time, as the start-up ramp does) while mining. `hold` powers the chain
/// down but keeps the current task; clearing it brings the chain back up.
#[derive(Debug)]
pub struct ChainControl {
    frequency_mhz: AtomicU32,
    hold: AtomicBool,
}

impl ChainControl {
    pub fn new(frequency_mhz: u32) -> Self {
        Self {
            frequency_mhz: AtomicU32::new(frequency_mhz),
            hold: AtomicBool::new(false),
        }
    }

    pub fn set_frequency(&self, mhz: u32) {
        self.frequency_mhz
            .store(mhz.max(INIT_FREQ), Ordering::Relaxed);
    }

    pub fn frequency(&self) -> u32 {
        self.frequency_mhz.load(Ordering::Relaxed)
    }

    pub fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::Relaxed);
    }

    pub fn held(&self) -> bool {
        self.hold.load(Ordering::Relaxed)
    }
}

/// Retry delay after a failed bring-up.
const BRING_UP_RETRY: Duration = Duration::from_secs(30);

enum Cmd {
    Task {
        task: HashTask,
        replace: bool,
        resp: oneshot::Sender<Result<Option<HashTask>>>,
    },
    Idle {
        resp: oneshot::Sender<Result<Option<HashTask>>>,
    },
    Shutdown,
}

/// Scheduler-facing handle.
pub struct A3197sThread {
    name: String,
    cmd_tx: std_mpsc::Sender<Cmd>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
    capabilities: HashThreadCapabilities,
    status: Arc<RwLock<HashThreadStatus>>,
    nameplate: HashRate,
}

impl A3197sThread {
    /// Start the worker. `fault` stops it (the board sets it on a safety
    /// trip); `control` sets frequency and hold while it runs.
    pub fn spawn<L, P>(
        name: String,
        config: A3197sConfig,
        chain: Chain<L, P>,
        power: Box<dyn ChainPower>,
        telemetry: SharedTelemetry,
        fault: Arc<AtomicBool>,
        control: Arc<ChainControl>,
    ) -> Result<Self>
    where
        L: Link + Send + 'static,
        P: RiPin + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel(100);
        let status = Arc::new(RwLock::new(HashThreadStatus::default()));
        let chips = config.expected_chips.unwrap_or(66) as f64;
        let nameplate =
            HashRate((chips * config.freq_mhz as f64 * config.gh_per_chip_mhz * 1e9) as u64);
        let worker = Worker {
            config,
            chain,
            power,
            telemetry,
            fault,
            control,
            freq: 0,
            last_freq_step: Instant::now(),
            retry_at: None,
            status: Arc::clone(&status),
            event_tx: event_tx.clone(),
            chips: 0,
            up: false,
            task: None,
            task_since: Instant::now(),
            extranonces: None,
            ring: (0..RING).map(|_| None).collect(),
            next_note: 0,
            versions: None,
            next_chip: 0,
            chip_target: Target::MAX,
            chip_work: Work::from_le_bytes([0; 32]),
            window_start: Instant::now(),
            window_shares: 0,
            windows: 0,
            last_status: Instant::now(),
            last_temp: Instant::now(),
            temp_chip: 0,
        };
        std::thread::Builder::new()
            .name("a3197s-chain".into())
            .spawn(move || worker.run(cmd_rx))?;
        Ok(Self {
            name,
            cmd_tx,
            event_tx,
            event_rx: Some(event_rx),
            capabilities: HashThreadCapabilities::default(),
            status,
            nameplate,
        })
    }

    async fn call(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<Option<HashTask>>>) -> Cmd,
    ) -> Result<Option<HashTask>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(make(tx))
            .map_err(|_| anyhow!("chain worker stopped"))?;
        rx.await.map_err(|_| anyhow!("chain worker stopped"))?
    }
}

impl Drop for A3197sThread {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Shutdown);
    }
}

#[async_trait]
impl HashThread for A3197sThread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        let _ = self
            .event_tx
            .send(HashThreadEvent::ExpectedHashRate(self.nameplate))
            .await;
        Ok(())
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        self.call(|resp| Cmd::Task {
            task: new_task,
            replace: false,
            resp,
        })
        .await
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        self.call(|resp| Cmd::Task {
            task: new_task,
            replace: true,
            resp,
        })
        .await
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        self.call(|resp| Cmd::Idle { resp }).await
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.read().unwrap().clone()
    }
}

struct WorkRecord {
    note: u32,
    chip: u16,
    task: HashTask,
    extranonce: Option<Extranonce>,
    merkle_root: bitcoin::TxMerkleNode,
    ntime: u32,
}

struct Worker<L: Link, P: RiPin> {
    config: A3197sConfig,
    chain: Chain<L, P>,
    power: Box<dyn ChainPower>,
    telemetry: SharedTelemetry,
    fault: Arc<AtomicBool>,
    control: Arc<ChainControl>,
    /// PLL0 frequency the chips run at now, MHz (0 when down).
    freq: u32,
    last_freq_step: Instant,
    /// After a failed bring-up, no new attempt before this.
    retry_at: Option<Instant>,
    status: Arc<RwLock<HashThreadStatus>>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    chips: u32,
    up: bool,
    task: Option<HashTask>,
    task_since: Instant,
    extranonces: Option<ExtranonceIter>,
    ring: Vec<Option<WorkRecord>>,
    next_note: u32,
    versions: Option<[u32; 8]>,
    next_chip: u32,
    chip_target: Target,
    chip_work: Work,
    window_start: Instant,
    window_shares: u64,
    /// Completed status windows.
    windows: u64,
    last_status: Instant,
    last_temp: Instant,
    temp_chip: u32,
}

/// Chip target registers for a difficulty (SDK `mc_asic_target`):
/// target bits [223:192] and [191:160].
fn chip_target_regs(target: Target) -> (u32, u32) {
    let b = target.to_be_bytes();
    (
        u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
    )
}

impl<L: Link, P: RiPin> Worker<L, P> {
    fn run(mut self, cmd_rx: std_mpsc::Receiver<Cmd>) {
        self.chip_target = Difficulty::from(self.config.chip_difficulty).to_target();
        self.chip_work = self.chip_target.to_work();
        loop {
            if self.fault.load(Ordering::SeqCst) {
                error!("A3197S chain stopped by a board safety trip");
                self.shut_down();
                return; // drops event_tx: the scheduler removes this thread
            }
            let cmd = if self.task.is_some() && self.up {
                cmd_rx.try_recv().ok()
            } else {
                match cmd_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(c) => Some(c),
                    Err(std_mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std_mpsc::RecvTimeoutError::Disconnected) => Some(Cmd::Shutdown),
                }
            };
            match cmd {
                Some(Cmd::Shutdown) => {
                    self.shut_down();
                    return;
                }
                Some(Cmd::Idle { resp }) => {
                    let old = self.task.take();
                    self.shut_down();
                    let _ = resp.send(Ok(old));
                }
                Some(Cmd::Task {
                    task,
                    replace,
                    resp,
                }) => {
                    let r = self.assign(task, replace);
                    let _ = resp.send(r);
                }
                None => {}
            }
            if self.task.is_none() {
                continue;
            }
            if self.control.held() {
                if self.up {
                    info!("A3197S chain: hold requested");
                    self.shut_down();
                }
            } else if !self.up {
                if self.retry_at.is_none_or(|t| Instant::now() >= t) {
                    if let Err(e) = self.bring_up() {
                        error!(error = %e, "A3197S chain bring-up failed; retrying later");
                        self.shut_down();
                        self.retry_at = Some(Instant::now() + BRING_UP_RETRY);
                    } else {
                        self.retry_at = None;
                    }
                }
            } else if let Err(e) = self.step() {
                error!(error = %e, "A3197S chain link failed; powering off");
                self.shut_down();
                self.task = None;
            }
        }
    }

    fn assign(&mut self, task: HashTask, replace: bool) -> Result<Option<HashTask>> {
        if task.extranonce_range.is_none() && task.extranonce.is_none() {
            bail!("A3197S chains need extranonce iteration (one extranonce per chip)");
        }
        if !self.up
            && !self.control.held()
            && let Err(e) = self.bring_up()
        {
            self.shut_down();
            return Err(e);
        }
        if replace {
            self.ring.iter_mut().for_each(|r| *r = None);
        }
        self.extranonces = task.extranonce_range.as_ref().map(|r| r.iter());
        self.task_since = Instant::now();
        let old = self.task.replace(task);
        self.set_active(true);
        Ok(old)
    }

    fn shut_down(&mut self) {
        if self.up || self.chips > 0 {
            info!("A3197S chain: powering off");
        }
        let _ = self.chain.hold();
        if let Err(e) = self.power.power_off() {
            error!(error = %e, "A3197S chain: power off failed");
        }
        self.up = false;
        self.freq = 0;
        self.versions = None;
        self.set_active(false);
        let mut t = self.telemetry.lock().unwrap();
        t.running = false;
        t.freq_mhz = 0;
        t.link_errors = self.chain.stats.read_errors;
    }

    fn set_active(&self, active: bool) {
        self.status.write().unwrap().is_active = active;
    }

    fn check_fault(&self) -> Result<()> {
        if self.fault.load(Ordering::SeqCst) {
            bail!("board safety trip");
        }
        Ok(())
    }

    fn bring_up(&mut self) -> Result<()> {
        let c = &mut self.chain;
        c.hold()?; // chips must power up held (stock RTOS order)
        info!("A3197S chain: powering on");
        self.power.power_on()?;
        let c = &mut self.chain;
        c.open()?;
        c.enter_config_mode()?;
        let mut n = 0;
        for attempt in 0..5 {
            n = c.enumerate()?;
            if n > 0 && n <= 1023 {
                break;
            }
            warn!(attempt, "A3197S enumeration found no chips; retrying");
            n = 0;
            c.enter_work_mode()?;
            std::thread::sleep(Duration::from_millis(500));
            c.hold()?;
            std::thread::sleep(Duration::from_millis(500));
        }
        if n == 0 {
            bail!("A3197S enumeration failed");
        }
        if let Some(want) = self.config.expected_chips
            && n != want
        {
            bail!("A3197S chain has {n} chips, expected {want}");
        }
        self.chips = n;
        info!(chips = n, "A3197S chain enumerated");
        c.config_asic()?;
        c.set_baud(BAUD_HIGH)?;
        let st = c
            .uart_status((n - 1) as u16)?
            .ok_or_else(|| anyhow!("no reply from the last chip at {BAUD_HIGH} baud"))?;
        debug!(
            status = format!("{st:#010x}"),
            "A3197S last chip at high baud"
        );

        c.set_pll(BROADCAST, false, &PllConfig::with_points([INIT_FREQ; 4]))?;
        c.select(BROADCAST);
        let (th, tl) = chip_target_regs(self.chip_target);
        c.set_target(th, tl)?;
        c.enter_work_mode()?;
        let target = self.control.frequency().max(INIT_FREQ);
        let mut f = INIT_FREQ;
        while f < target {
            f = (f + FREQ_INTERVAL).min(target);
            self.chain
                .set_pll(BROADCAST, true, &PllConfig::from_base(f))?;
            self.telemetry.lock().unwrap().freq_mhz = f;
            std::thread::sleep(self.config.ramp_step);
            self.check_fault()?;
        }
        let c = &mut self.chain;
        c.select(BROADCAST);
        c.mx2_reset()?;
        c.config_coreregs()?;
        {
            let mut t = self.telemetry.lock().unwrap();
            t.chips = n;
            t.chip_temps = vec![None; n as usize];
            t.chip_shares = vec![0; n as usize];
            t.passes = 0;
            t.chip_answered = vec![None; n as usize];
            t.running = true;
            t.freq_mhz = target;
        }
        self.up = true;
        self.freq = target;
        self.last_freq_step = Instant::now();
        self.next_chip = 0;
        self.window_start = Instant::now();
        self.window_shares = 0;
        self.set_active(self.task.is_some());
        info!(chips = n, freq_mhz = target, "A3197S chain running");
        Ok(())
    }

    /// Visit one chip: collect its nonces, give it new work.
    fn step(&mut self) -> Result<()> {
        let chip = self.next_chip as u16;
        self.next_chip = (self.next_chip + 1) % self.chips;

        self.chain.select(chip);
        let nonces = self.chain.read_nonces()?;
        self.telemetry
            .lock()
            .unwrap()
            .record_visit(chip, nonces.is_some(), self.next_chip == 0);
        if let Some(nonces) = nonces {
            for n in nonces {
                self.check_nonce(n);
            }
        }

        let first_pass = self.versions.is_none();
        let work = self.next_work(chip)?;
        if self.versions != Some(work.versions) {
            self.chain.select(BROADCAST);
            self.chain.write_versions(&work.versions)?;
            self.versions = Some(work.versions);
        }
        self.chain.select(chip);
        self.chain.send_work(&work)?;
        if first_pass {
            self.chain.enable_nonce_return()?;
        }

        if self.last_temp.elapsed() >= Duration::from_millis(400) {
            self.last_temp = Instant::now();
            self.read_temp()?;
        }
        self.follow_frequency()?;
        if self.last_status.elapsed() >= Duration::from_secs(5) {
            self.publish_status();
        }
        std::thread::sleep(self.config.cadence);
        Ok(())
    }

    /// Step the PLLs one 20 MHz step toward the requested frequency, at most
    /// once per ramp step, with the sequence the start-up ramp uses.
    fn follow_frequency(&mut self) -> Result<()> {
        let want = self.control.frequency().max(INIT_FREQ);
        if want == self.freq || self.last_freq_step.elapsed() < self.config.ramp_step {
            return Ok(());
        }
        let f = if want > self.freq {
            (self.freq + FREQ_INTERVAL).min(want)
        } else {
            self.freq.saturating_sub(FREQ_INTERVAL).max(want)
        };
        self.chain
            .set_pll(BROADCAST, true, &PllConfig::from_base(f))?;
        self.freq = f;
        self.last_freq_step = Instant::now();
        self.telemetry.lock().unwrap().freq_mhz = f;
        if f == want {
            info!(freq_mhz = f, "A3197S chain frequency reached");
        }
        Ok(())
    }

    fn read_temp(&mut self) -> Result<()> {
        let chip = self.temp_chip as u16;
        self.temp_chip = (self.temp_chip + 1) % self.chips;
        self.chain.pvt_select(true, chip)?;
        let t = self.chain.chip_temp()?.map(|t| t as f32);
        if let Some(slot) = self
            .telemetry
            .lock()
            .unwrap()
            .chip_temps
            .get_mut(chip as usize)
        {
            *slot = t;
        }
        Ok(())
    }

    fn next_work(&mut self, chip: u16) -> Result<ChipWork> {
        let task = self.task.as_ref().unwrap();
        let template = task.template.as_ref();
        let extranonce = match self.extranonces.as_mut() {
            Some(it) => match it.next() {
                Some(e) => Some(e),
                None => {
                    let _ = self.event_tx.try_send(HashThreadEvent::WorkExhausted {
                        extranonce_searched: 0,
                    });
                    self.extranonces = task.extranonce_range.as_ref().map(|r| r.iter());
                    self.extranonces.as_mut().and_then(|it| it.next())
                }
            },
            None => task.extranonce,
        };
        let merkle_root = match &template.merkle_root {
            MerkleRootKind::Fixed(m) => *m,
            MerkleRootKind::Computed(_) => template.compute_merkle_root(
                extranonce
                    .as_ref()
                    .ok_or_else(|| anyhow!("no extranonce"))?,
            )?,
        };
        let ntime = task.ntime + self.task_since.elapsed().as_secs() as u32;
        let header = BlockHeader {
            version: template.version.base(),
            prev_blockhash: template.prev_blockhash,
            merkle_root,
            time: ntime,
            bits: template.bits,
            nonce: 0,
        };
        let bytes: [u8; 80] = bitcoin::consensus::serialize(&header)
            .try_into()
            .map_err(|_| anyhow!("header is not 80 bytes"))?;
        let note = self.next_note;
        self.next_note = self.next_note.wrapping_add(1);
        let work = work::build(
            &bytes,
            version_mask(task),
            [note, JOB_TAG, (chip as u32).swap_bytes(), 0],
        );
        self.ring[note as usize % RING] = Some(WorkRecord {
            note,
            chip,
            task: task.clone(),
            extranonce,
            merkle_root,
            ntime,
        });
        Ok(work)
    }

    fn check_nonce(&mut self, n: NonceRecord) {
        if n.job_id != JOB_TAG {
            return;
        }
        let Some(rec) = self.ring[n.note0 as usize % RING]
            .as_ref()
            .filter(|r| r.note == n.note0)
        else {
            trace!(note = n.note0, "A3197S nonce for unknown or replaced work");
            self.telemetry.lock().unwrap().stale_nonces += 1;
            return;
        };
        let template = rec.task.template.as_ref();
        let base = template.version.base().to_consensus() as u32;
        let version =
            Version::from_consensus(n.header_version(base, version_mask(&rec.task)) as i32);
        let header = BlockHeader {
            version,
            prev_blockhash: template.prev_blockhash,
            merkle_root: rec.merkle_root,
            time: rec.ntime + n.ntime_offset as u32,
            bits: template.bits,
            nonce: n.header_nonce(),
        };
        let hash = header.block_hash();
        let mut t = self.telemetry.lock().unwrap();
        if !self.chip_target.is_met_by(hash) {
            t.hw_errors += 1;
            debug!(
                chip = n.asic_id,
                nonce = format!("{:#010x}", n.nonce),
                "A3197S hardware error"
            );
            return;
        }
        t.shares += 1;
        if let Some(c) = t.chip_shares.get_mut(rec.chip as usize) {
            *c += 1;
        }
        drop(t);
        self.window_shares += 1;
        if rec.task.share_target.is_met_by(hash) {
            let share = Share {
                nonce: header.nonce,
                hash,
                version,
                ntime: header.time,
                extranonce: rec.extranonce,
                expected_work: max(self.chip_work, rec.task.share_target.to_work()),
            };
            let _ = rec.task.share_tx.blocking_send(share);
        }
    }

    fn publish_status(&mut self) {
        let secs = self.window_start.elapsed().as_secs_f64();
        let rate =
            self.window_shares as f64 * self.config.chip_difficulty as f64 * 4294967296.0 / secs;
        let tel = self.telemetry.lock().unwrap().clone();
        {
            let mut s = self.status.write().unwrap();
            s.hashrate = HashRate(rate as u64);
            s.chip_shares_found = tel.shares;
            s.hardware_errors = tel.hw_errors;
            s.temperature_c = tel.max_temp();
        }
        self.telemetry.lock().unwrap().link_errors = self.chain.stats.read_errors;
        let window_done = secs > 60.0;
        if window_done {
            // Once per window: the counters for tuning and health checks.
            info!(
                hashrate = %HashRate(rate as u64),
                window_s = secs as u64,
                shares = tel.shares,
                hw = tel.hw_errors,
                link = self.chain.stats.read_errors,
                stale = tel.stale_nonces,
                max_temp = ?tel.max_temp(),
                "A3197S chain status"
            );
            self.windows += 1;
            if self.windows.is_multiple_of(10) && !tel.chip_shares.is_empty() {
                // Cumulative shares per chip, to find weak chips.
                let list: Vec<String> = tel.chip_shares.iter().map(u64::to_string).collect();
                info!(shares = list.join(" "), "A3197S per-chip shares");
            }
            self.window_start = Instant::now();
            self.window_shares = 0;
        } else {
            debug!(
                hashrate = %HashRate(rate as u64),
                shares = tel.shares,
                hw = tel.hw_errors,
                "A3197S chain status"
            );
        }
        self.last_status = Instant::now();
    }
}

/// Version-rolling mask (bits 13..28) of a task.
fn version_mask(task: &HashTask) -> u32 {
    (u16::from_be_bytes(*task.template.version.gp_bits_mask().as_bytes()) as u32) << 13
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(chips: usize) -> ChainTelemetry {
        ChainTelemetry {
            chip_answered: vec![None; chips],
            ..Default::default()
        }
    }

    #[test]
    fn chain_telemetry_record_visit_stamps_current_pass() {
        let mut t = chain(2);
        t.record_visit(0, true, false);
        t.record_visit(1, true, true);
        assert_eq!(t.chip_answered, [Some(0), Some(0)]);
        t.record_visit(0, true, false);
        assert_eq!(t.chip_answered, [Some(1), Some(0)]);
    }

    #[test]
    fn chain_telemetry_record_visit_miss_keeps_last_answer() {
        let mut t = chain(1);
        t.record_visit(0, true, true);
        t.record_visit(0, false, true);
        assert_eq!(t.chip_answered, [Some(0)]);
    }

    #[test]
    fn chain_telemetry_record_visit_pass_done_advances_passes() {
        let mut t = chain(2);
        t.record_visit(0, false, false);
        assert_eq!(t.passes, 0);
        t.record_visit(1, false, true);
        assert_eq!(t.passes, 1);
    }

    #[test]
    fn chain_telemetry_record_visit_ignores_unknown_chip() {
        let mut t = chain(1);
        t.record_visit(5, true, true);
        assert_eq!(t.chip_answered, [None]);
        assert_eq!(t.passes, 1);
    }
}
