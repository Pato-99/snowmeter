//! Over-the-air updates from GitHub releases.
//!
//! - `ota_task` downloads the signed manifest (`snowmeter.manifest`) of the latest release
//!   shortly after boot, every 12 h and on request, checks its Ed25519 signature with the key
//!   compiled in from `ota-public-key.txt`, and reports the latest version to Home Assistant.
//! - "Install" downloads `snowmeter.bin` of that release into the other app slot while hashing
//!   it, compares size and SHA-256 with the manifest, switches the slot and restarts.
//! - The new image starts as "on trial". It confirms itself after the first MQTT connection.
//!   If it restarts [`MAX_TRIAL_BOOTS`] times without that (e.g. a crash loop), or can't reach
//!   the broker in time (see `main`), the previous slot is booted again.
//!
//! TLS certificates are not verified: the manifest signature and the image hash protect the
//! update, TLS is only needed because GitHub serves files over HTTPS.

use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, Ordering},
};

use embassy_futures::select::{Either, select};
use embassy_net::{IpAddress, Stack, dns::DnsQueryType, tcp::TcpSocket};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::Write as _;
use embedded_tls::{Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, UnsecureProvider};
use esp_bootloader_esp_idf::{
    ota::OtaImageState,
    ota_updater::OtaUpdater,
    partitions::{self, AppPartitionSubType, PartitionType},
};
use esp_hal::rng::Rng;
use log::{error, info, warn};
use sha2::{Digest, Sha256};
use snowmeter_core::ota::{
    MAX_MANIFEST_LEN, Manifest, hex, is_newer, parse_response, split_https_url,
};

use crate::{
    FW_VERSION,
    store::{self, Store},
};

/// GitHub repository `owner/name` with the releases (from `OTA_REPO` or the `origin` remote).
const REPO: &str = env!("SNOWMETER_OTA_REPO");
/// For testing: download from `<OTA_BASE_URL>/snowmeter.manifest` and `/snowmeter.bin` instead.
const BASE_URL: &str = env!("SNOWMETER_OTA_BASE_URL");
const PUBLIC_KEY: [u8; 32] = parse_key(include_str!("../../../ota-public-key.txt"));

const MANIFEST_ASSET: &str = "snowmeter.manifest";
const IMAGE_ASSET: &str = "snowmeter.bin";

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(2 * 60);
const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);
const RETRY_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Boots a new image may take to confirm itself before the previous one comes back.
const MAX_TRIAL_BOOTS: u8 = 3;
const MAX_REDIRECTS: usize = 5;
/// TLS records can be 16 KiB plus overhead; GitHub doesn't negotiate smaller ones.
const TLS_READ_BUF: usize = 16 * 1024 + 256;
const TLS_WRITE_BUF: usize = 4096;
const SECTOR: usize = 4096;
/// First byte of an ESP app image.
const IMAGE_MAGIC: u8 = 0xE9;

pub enum Command {
    Check,
    Install,
}

/// Commands from Home Assistant.
pub static COMMAND: Signal<CriticalSectionRawMutex, Command> = Signal::new();
/// The update status changed; the MQTT task publishes it.
pub static CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

#[derive(Clone, Default)]
pub struct Status {
    /// Latest release, once a check succeeded.
    pub latest: Option<String>,
    pub in_progress: bool,
    pub percent: Option<u8>,
}

static STATUS: Mutex<CriticalSectionRawMutex, RefCell<Status>> = Mutex::new(RefCell::new(Status {
    latest: None,
    in_progress: false,
    percent: None,
}));
/// The running image is on trial (not confirmed yet).
static PENDING: AtomicBool = AtomicBool::new(false);

pub fn status() -> Status {
    STATUS.lock(|s| s.borrow().clone())
}

fn set_status(f: impl FnOnce(&mut Status)) {
    STATUS.lock(|s| f(&mut s.borrow_mut()));
    CHANGED.signal(());
}

/// Release page for Home Assistant's "release notes" link.
pub fn release_url(version: &str) -> Option<String> {
    (!REPO.is_empty()).then(|| {
        if is_newer(version, "0.0.0") {
            format!("https://github.com/{REPO}/releases/tag/v{version}")
        } else {
            format!("https://github.com/{REPO}/releases")
        }
    })
}

fn manifest_url() -> Option<String> {
    if !BASE_URL.is_empty() {
        Some(format!("{BASE_URL}/{MANIFEST_ASSET}"))
    } else if !REPO.is_empty() {
        Some(format!(
            "https://github.com/{REPO}/releases/latest/download/{MANIFEST_ASSET}"
        ))
    } else {
        None
    }
}

fn image_url(version: &str) -> String {
    if BASE_URL.is_empty() {
        format!("https://github.com/{REPO}/releases/download/v{version}/{IMAGE_ASSET}")
    } else {
        format!("{BASE_URL}/{IMAGE_ASSET}")
    }
}

// ---------------------------------------------------------------------------
// Boot: trial handling
// ---------------------------------------------------------------------------

/// Run early at boot. Initialises the OTA data after a USB flash and counts boots of an image
/// on trial; rolls back to the other slot after too many.
pub fn boot_check(store: &mut Store) {
    let info = match slot_info(store.flash()) {
        Ok(Some(info)) => info,
        Ok(None) => {
            warn!(
                "OTA: no OTA slots in the partition table; flash once over USB with partitions.csv"
            );
            return;
        }
        Err(e) => {
            error!("OTA: cannot read the OTA data: {e:?}");
            return;
        }
    };
    info!("OTA: running {:?}, state {:?}", info.booted, info.state);
    if info.state != OtaImageState::New && info.state != OtaImageState::PendingVerify {
        if store.trial().is_some() {
            store.clear_trial();
        }
        return;
    }
    let slot = slot_number(info.booted);
    let boots = match store.trial() {
        Some((s, n)) if s == slot => n.saturating_add(1),
        _ => 1,
    };
    if boots > MAX_TRIAL_BOOTS {
        error!("OTA: new firmware did not confirm itself in {MAX_TRIAL_BOOTS} boots, rolling back");
        roll_back(store);
    }
    store.set_trial(slot, boots);
    PENDING.store(true, Ordering::Relaxed);
    info!("OTA: new firmware on trial, boot {boots} of {MAX_TRIAL_BOOTS}");
}

/// Whether the running image still has to confirm itself.
pub fn pending() -> bool {
    PENDING.load(Ordering::Relaxed)
}

/// Marks the running image as good; called once MQTT works.
pub fn confirm() {
    // single core: load + store is enough
    if !PENDING.load(Ordering::Relaxed) {
        return;
    }
    PENDING.store(false, Ordering::Relaxed);
    let result = store::with(|s| {
        let r = with_ota_data(s.flash(), |ota| {
            ota.set_current_ota_state(OtaImageState::Valid)
        });
        s.clear_trial();
        r
    });
    match result {
        Some(Ok(())) => info!("OTA: firmware {FW_VERSION} confirmed"),
        other => error!("OTA: confirming the firmware failed: {other:?}"),
    }
}

/// Boots the other slot again and restarts.
pub fn roll_back(store: &mut Store) -> ! {
    let result = (|| {
        let info = slot_info(store.flash())?.ok_or(partitions::Error::Invalid)?;
        let previous = other_slot(info.booted)?;
        with_ota_data(store.flash(), |ota| {
            ota.set_current_ota_state(OtaImageState::Invalid)?;
            ota.set_current_app_partition(previous)?;
            ota.set_current_ota_state(OtaImageState::Valid)
        })
    })();
    if let Err(e) = result {
        error!("OTA: rollback failed: {e:?}");
    }
    store.clear_trial();
    esp_hal::system::software_reset()
}

/// Heap buffer for the partition table (`Box::new([0; N])` would build it on the stack first).
fn table_buffer() -> Box<[u8; partitions::PARTITION_TABLE_MAX_LEN]> {
    vec![0u8; partitions::PARTITION_TABLE_MAX_LEN]
        .into_boxed_slice()
        .try_into()
        .expect("length matches")
}

struct SlotInfo {
    booted: AppPartitionSubType,
    state: OtaImageState,
}

/// Which slot runs and its state; `None` without OTA partitions.
fn slot_info(
    flash: &mut esp_storage::FlashStorage<'static>,
) -> Result<Option<SlotInfo>, partitions::Error> {
    let mut buf = table_buffer();
    let booted = {
        let table = partitions::read_partition_table(flash, &mut buf[..])?;
        match table.booted_partition()?.map(|p| p.partition_type()) {
            Some(PartitionType::App(
                app @ (AppPartitionSubType::Ota0 | AppPartitionSubType::Ota1),
            )) => app,
            _ => return Ok(None),
        }
    };
    let Ok(mut updater) = OtaUpdater::new(flash, &mut buf) else {
        return Ok(None);
    };
    let mut ota = updater.ota_data()?;
    if ota.current_app_partition()? == AppPartitionSubType::Factory {
        // Blank OTA data, as after a USB flash: record the slot we run from. (Going from
        // "factory" directly to ota_1 computes a wrong sequence number in this crate version.)
        ota.set_current_app_partition(AppPartitionSubType::Ota0)?;
        if booted != AppPartitionSubType::Ota0 {
            ota.set_current_app_partition(booted)?;
        }
        ota.set_current_ota_state(OtaImageState::Valid)?;
        info!("OTA: initialised OTA data");
    }
    let state = ota.current_ota_state().unwrap_or(OtaImageState::Undefined);
    Ok(Some(SlotInfo { booted, state }))
}

fn slot_number(slot: AppPartitionSubType) -> u8 {
    match slot {
        AppPartitionSubType::Ota1 => 1,
        _ => 0,
    }
}

fn other_slot(slot: AppPartitionSubType) -> Result<AppPartitionSubType, partitions::Error> {
    match slot {
        AppPartitionSubType::Ota0 => Ok(AppPartitionSubType::Ota1),
        AppPartitionSubType::Ota1 => Ok(AppPartitionSubType::Ota0),
        _ => Err(partitions::Error::Invalid),
    }
}

fn with_ota_data<R>(
    flash: &mut esp_storage::FlashStorage<'static>,
    f: impl FnOnce(&mut esp_bootloader_esp_idf::ota::Ota<'_, 'static>) -> Result<R, partitions::Error>,
) -> Result<R, partitions::Error> {
    let mut buf = table_buffer();
    let mut updater = OtaUpdater::new(flash, &mut buf)?;
    let mut ota = updater.ota_data()?;
    f(&mut ota)
}

/// Absolute offset and size of the slot that is not running.
fn target_slot(
    flash: &mut esp_storage::FlashStorage<'static>,
) -> Result<(AppPartitionSubType, u32, u32), partitions::Error> {
    let mut buf = vec![0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let table = partitions::read_partition_table(flash, &mut buf)?;
    let booted = table
        .booted_partition()?
        .ok_or(partitions::Error::Invalid)?;
    let PartitionType::App(booted) = booted.partition_type() else {
        return Err(partitions::Error::Invalid);
    };
    let target = other_slot(booted)?;
    let part = table
        .find_partition(PartitionType::App(target))?
        .ok_or(partitions::Error::Invalid)?;
    Ok((target, part.offset(), part.len()))
}

// ---------------------------------------------------------------------------
// Task
// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
pub async fn ota_task(stack: Stack<'static>) {
    let Some(url) = manifest_url() else {
        info!("OTA: no repository configured (OTA_REPO), update checks are off");
        loop {
            COMMAND.wait().await;
            warn!("OTA: no repository configured (OTA_REPO)");
        }
    };
    info!("OTA: releases from {url}");
    let mut next_check = Instant::now() + FIRST_CHECK_DELAY;
    loop {
        let command = match select(Timer::at(next_check), COMMAND.wait()).await {
            Either::First(()) => Command::Check,
            Either::Second(c) => c,
        };
        if !stack.is_config_up() {
            warn!("OTA: no network, trying again later");
            next_check = Instant::now() + RETRY_INTERVAL;
            continue;
        }
        let manifest = match check(stack, &url).await {
            Ok(m) => {
                next_check = Instant::now() + CHECK_INTERVAL;
                let newer = is_newer(&m.version, FW_VERSION);
                info!(
                    "OTA: latest release {} ({})",
                    m.version,
                    if newer {
                        "update available"
                    } else {
                        "up to date"
                    }
                );
                set_status(|s| s.latest = Some(m.version.clone()));
                m
            }
            Err(e) => {
                warn!("OTA: update check failed: {e}");
                next_check = Instant::now() + RETRY_INTERVAL;
                continue;
            }
        };
        if let Command::Install = command {
            if !is_newer(&manifest.version, FW_VERSION) {
                warn!(
                    "OTA: {} is not newer than {FW_VERSION}, nothing to install",
                    manifest.version
                );
                CHANGED.signal(());
                continue;
            }
            if let Err(e) = install(stack, &manifest).await {
                error!("OTA: update to {} failed: {e}", manifest.version);
            }
            set_status(|s| {
                s.in_progress = false;
                s.percent = None;
            });
        }
    }
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn check(stack: Stack<'static>, url: &str) -> Result<Manifest, &'static str> {
    let mut sink = MemorySink(Vec::new());
    https_get(stack, url, &mut sink).await?;
    let text = core::str::from_utf8(&sink.0).map_err(|_| "manifest is not UTF-8")?;
    let manifest = Manifest::parse(text)?;
    manifest.verify(&PUBLIC_KEY)?;
    Ok(manifest)
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn install(stack: Stack<'static>, manifest: &Manifest) -> Result<(), &'static str> {
    let (slot, offset, capacity) = store::with(|s| target_slot(s.flash()))
        .ok_or("no settings partition")?
        .map_err(|_| "no free OTA slot (flash once over USB with partitions.csv)")?;
    if manifest.size > capacity {
        return Err("image larger than the OTA slot");
    }
    info!(
        "OTA: installing {} ({} KiB) into {slot:?}, free heap {} KiB",
        manifest.version,
        manifest.size / 1024,
        esp_alloc::HEAP.free() / 1024
    );
    set_status(|s| {
        s.in_progress = true;
        s.percent = Some(0);
    });

    let mut sink = FlashSink::new(offset, manifest.size);
    https_get(stack, &image_url(&manifest.version), &mut sink).await?;
    let digest = sink.finish()?;
    if digest != manifest.sha256 {
        warn!(
            "OTA: image SHA-256 {} does not match the manifest",
            hex(&digest)
        );
        return Err("image hash does not match the signed manifest");
    }

    store::with(|s| {
        let r = with_ota_data(s.flash(), |ota| {
            ota.set_current_app_partition(slot)?;
            ota.set_current_ota_state(OtaImageState::New)
        });
        s.set_trial(slot_number(slot), 0);
        r
    })
    .ok_or("no settings partition")?
    .map_err(|_| "switching the app slot failed")?;

    info!("OTA: {} installed, restarting", manifest.version);
    set_status(|s| s.percent = Some(100));
    Timer::after(Duration::from_secs(2)).await; // let MQTT send the 100 %
    esp_hal::system::software_reset()
}

// ---------------------------------------------------------------------------
// Download targets
// ---------------------------------------------------------------------------

trait Sink {
    fn begin(&mut self, content_length: Option<usize>) -> Result<(), &'static str>;
    fn data(&mut self, bytes: &[u8]) -> Result<(), &'static str>;
}

struct MemorySink(Vec<u8>);

impl Sink for MemorySink {
    fn begin(&mut self, content_length: Option<usize>) -> Result<(), &'static str> {
        self.0.clear();
        match content_length {
            Some(n) if n > MAX_MANIFEST_LEN => Err("manifest too large"),
            _ => Ok(()),
        }
    }

    fn data(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        if self.0.len() + bytes.len() > MAX_MANIFEST_LEN {
            return Err("manifest too large");
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }
}

/// Writes the image sector by sector into the target slot while hashing it.
struct FlashSink {
    offset: u32,
    size: u32,
    written: u32,
    sector: Vec<u8>,
    filled: usize,
    hasher: Sha256,
    reported: u8,
}

impl FlashSink {
    fn new(offset: u32, size: u32) -> Self {
        Self {
            offset,
            size,
            written: 0,
            sector: vec![0xFF; SECTOR],
            filled: 0,
            hasher: Sha256::new(),
            reported: 0,
        }
    }

    fn received(&self) -> u32 {
        self.written + self.filled as u32
    }

    fn flush_sector(&mut self) -> Result<(), &'static str> {
        self.sector[self.filled..].fill(0xFF);
        let address = self.offset + self.written;
        store::with(|s| s.flash().write(address, &self.sector))
            .ok_or("no settings partition")?
            .map_err(|_| "flash write failed")?;
        self.written += SECTOR as u32;
        self.filled = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<[u8; 32], &'static str> {
        if self.received() != self.size {
            return Err("image size does not match the manifest");
        }
        if self.filled > 0 {
            self.flush_sector()?;
        }
        Ok(self.hasher.finalize().into())
    }
}

impl Sink for FlashSink {
    fn begin(&mut self, content_length: Option<usize>) -> Result<(), &'static str> {
        match content_length {
            Some(n) if n != self.size as usize => Err("download size does not match the manifest"),
            _ => Ok(()),
        }
    }

    fn data(&mut self, mut bytes: &[u8]) -> Result<(), &'static str> {
        if self.received() == 0 && bytes.first().is_some_and(|&b| b != IMAGE_MAGIC) {
            return Err("download is not an ESP app image");
        }
        if self.received() as usize + bytes.len() > self.size as usize {
            return Err("download larger than the manifest says");
        }
        self.hasher.update(bytes);
        while !bytes.is_empty() {
            let n = bytes.len().min(SECTOR - self.filled);
            self.sector[self.filled..self.filled + n].copy_from_slice(&bytes[..n]);
            self.filled += n;
            bytes = &bytes[n..];
            if self.filled == SECTOR {
                self.flush_sector()?;
            }
        }
        let percent = (u64::from(self.received()) * 100 / u64::from(self.size.max(1))) as u8;
        if percent >= self.reported + 5 && percent < 100 {
            self.reported = percent;
            set_status(|s| s.percent = Some(percent));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// HTTPS client (GET, follows redirects)
// ---------------------------------------------------------------------------

enum Fetched {
    Done,
    Redirect(String),
}

async fn https_get(
    stack: Stack<'static>,
    url: &str,
    sink: &mut impl Sink,
) -> Result<(), &'static str> {
    let mut url = String::from(url);
    for _ in 0..=MAX_REDIRECTS {
        match fetch(stack, &url, sink).await? {
            Fetched::Done => return Ok(()),
            Fetched::Redirect(next) => url = next,
        }
    }
    Err("too many redirects")
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn fetch(
    stack: Stack<'static>,
    url: &str,
    sink: &mut impl Sink,
) -> Result<Fetched, &'static str> {
    let (host, port, path) = split_https_url(url).ok_or("unsupported URL (only https://)")?;
    let addr = match host.parse() {
        Ok(ip) => IpAddress::Ipv4(ip),
        Err(_) => *stack
            .dns_query(host, DnsQueryType::A)
            .await
            .map_err(|_| "DNS lookup failed")?
            .first()
            .ok_or("DNS: no address")?,
    };

    let (mut rx, mut tx) = (vec![0u8; 4096], vec![0u8; 1024]);
    let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
    socket.set_timeout(Some(Duration::from_secs(30)));
    socket
        .connect((addr, port))
        .await
        .map_err(|_| "TCP connect failed")?;

    let (mut read_buf, mut write_buf) = (vec![0u8; TLS_READ_BUF], vec![0u8; TLS_WRITE_BUF]);
    let config = TlsConfig::new()
        .with_server_name(host)
        .enable_rsa_signatures();
    let mut tls: TlsConnection<_, Aes128GcmSha256> =
        TlsConnection::new(socket, &mut read_buf, &mut write_buf);
    tls.open(TlsContext::new(
        &config,
        UnsecureProvider::new::<Aes128GcmSha256>(RadioRng(Rng::new())),
    ))
    .await
    .map_err(|e| {
        warn!("TLS handshake with {host}: {e:?}");
        "TLS handshake failed"
    })?;

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: snowmeter/{FW_VERSION}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(request.as_bytes())
        .await
        .map_err(|_| "TLS write failed")?;
    tls.flush().await.map_err(|_| "TLS write failed")?;

    // Response head (GitHub's redirect URLs are long, so allow a few KiB).
    let mut buf = vec![0u8; 4096];
    let mut len = 0;
    let (status, location, content_length, chunked, header_len) = loop {
        if len == buf.len() {
            return Err("response head too large");
        }
        let n = tls
            .read(&mut buf[len..])
            .await
            .map_err(|_| "TLS read failed")?;
        if n == 0 {
            return Err("connection closed before the response");
        }
        len += n;
        if let Some(r) = parse_response(&buf[..len])? {
            break (
                r.status,
                r.location.map(String::from),
                r.content_length,
                r.chunked,
                r.header_len,
            );
        }
    };
    match status {
        301 | 302 | 303 | 307 | 308 => {
            let _ = tls.close().await;
            return location
                .map(Fetched::Redirect)
                .ok_or("redirect without Location");
        }
        200 => {}
        _ => {
            warn!("HTTP {status} from {host}");
            return Err("unexpected HTTP status");
        }
    }
    if chunked {
        return Err("chunked responses are not supported");
    }

    sink.begin(content_length)?;
    sink.data(&buf[header_len..len])?;
    let mut received = len - header_len;
    while content_length.is_none_or(|total| received < total) {
        match tls.read(&mut buf).await {
            Ok(0) | Err(_) if content_length.is_none() => break,
            Ok(0) => return Err("connection closed during the download"),
            Ok(n) => {
                received += n;
                sink.data(&buf[..n])?;
            }
            Err(_) => return Err("TLS read failed during the download"),
        }
    }
    let _ = tls.close().await;
    Ok(Fetched::Done)
}

// ---------------------------------------------------------------------------

/// The hardware RNG produces true random numbers while the radio is on, which it always is
/// when this runs. esp-hal only marks `Trng` (which needs the ADC) as cryptographic.
struct RadioRng(Rng);

impl rand_core_06::RngCore for RadioRng {
    fn next_u32(&mut self) -> u32 {
        self.0.random()
    }

    fn next_u64(&mut self) -> u64 {
        (u64::from(self.0.random()) << 32) | u64::from(self.0.random())
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.read(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core_06::Error> {
        self.0.read(dest);
        Ok(())
    }
}

impl rand_core_06::CryptoRng for RadioRng {}

const fn parse_key(text: &str) -> [u8; 32] {
    const fn nibble(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("ota-public-key.txt must contain 64 hex digits"),
        }
    }
    let b = text.as_bytes();
    assert!(
        b.len() >= 64,
        "ota-public-key.txt must contain 64 hex digits"
    );
    let mut key = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        key[i] = (nibble(b[2 * i]) << 4) | nibble(b[2 * i + 1]);
        i += 1;
    }
    key
}
