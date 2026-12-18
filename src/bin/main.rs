//! Snow meter firmware: Seeed XIAO ESP32C3 + Benewake TF-Luna.
//!
//! - TF-Luna on UART1: D6/GPIO21 = TX (to Luna RX), D7/GPIO20 = RX (from Luna TX)
//! - SHT40 (enclosure temperature/humidity, optional) on I2C0: D4/GPIO6 = SDA, D5/GPIO7 = SCL
//! - Publishes to Home Assistant over MQTT, with MQTT discovery.
//! - Wi-Fi and MQTT settings live in flash and are set in a setup portal (see `portal.rs`).
//!   It opens when the broker can't be reached for a while, from Home Assistant, or by
//!   holding BOOT (GPIO9) for 3 s.
//! - The calibrated ground distance is kept as a retained MQTT message, so it
//!   survives reboots without using flash.
#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

extern crate alloc;

#[path = "main/ota.rs"]
mod ota;
#[path = "main/portal.rs"]
mod portal;
#[path = "main/store.rs"]
mod store;

use alloc::{boxed::Box, format, string::String, vec};
use core::cell::Cell;
use core::{
    net::Ipv4Addr,
    num::NonZero,
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_net::{
    DhcpConfig, IpAddress, Runner, Stack, StackResources, dns::DnsQueryType, tcp::TcpSocket,
};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_backtrace as _;
use esp_hal::{
    Async,
    clock::CpuClock,
    efuse::{self, InterfaceMacAddress},
    gpio::{Input, InputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    rng::Rng,
    timer::timg::TimerGroup,
    uart::{Config as UartConfig, Uart},
};
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config as WifiConfig, Interface, WifiController, sta::StationConfig,
};
use esp_storage::FlashStorage;
use log::{error, info, warn};
use rust_mqtt::{
    Bytes,
    buffer::AllocBuffer,
    client::{
        Client,
        event::Event,
        options::{
            ConnectOptions, PublicationOptions, SubscriptionOptions, TopicReference, WillOptions,
        },
    },
    config::KeepAlive,
    types::{MqttBinary, MqttString, TopicFilter, TopicName},
};
use snowmeter_core::{
    MAX_TILT_DEG, SampleWindow, settings::Settings, sht40, snow_depth_cm, tfluna,
};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

// ---------------------------------------------------------------------------
// Configuration (compile time, see .cargo/secrets.toml.example)
// ---------------------------------------------------------------------------

/// Setup portal network `<AP_NAME>-<last 6 hex digits of the MAC>` and its password. Used
/// until the device has them in flash (they are saved with the next settings); release builds
/// have none, so they keep what the device stored.
const AP_NAME: Option<&str> = non_empty(option_env!("AP_NAME"));
const AP_PASSWORD: Option<&str> = non_empty(option_env!("AP_PASSWORD"));
const _: () = assert!(
    match AP_NAME {
        Some(n) => n.len() <= 25,
        None => true,
    },
    "AP_NAME can be at most 25 bytes (the suffix adds 7)"
);
const _: () = assert!(
    match AP_PASSWORD {
        Some(p) => p.len() >= 8 && p.len() <= 63,
        None => true,
    },
    "AP_PASSWORD must be 8 to 63 characters long"
);

const COMPILED_MQTT_PORT: u16 = parse_port(option_env!("MQTT_PORT"));

/// Optional defaults, used while no settings are saved in flash. Settings saved in the
/// setup portal take precedence.
fn compiled_settings() -> Option<Settings> {
    let s = Settings {
        wifi_ssid: option_env!("WIFI_SSID")?.into(),
        wifi_password: option_env!("WIFI_PASSWORD").unwrap_or("").into(),
        mqtt_host: option_env!("MQTT_HOST")?.into(),
        mqtt_port: COMPILED_MQTT_PORT,
        mqtt_user: option_env!("MQTT_USER").unwrap_or("").into(),
        mqtt_password: option_env!("MQTT_PASSWORD").unwrap_or("").into(),
        ap_name: String::new(),
        ap_password: String::new(),
    };
    match s.validate() {
        Ok(()) => Some(s),
        Err(e) => {
            error!("compiled-in settings ignored: {e}");
            None
        }
    }
}

/// Without a connection to the MQTT broker for this long (no Wi-Fi, wrong password, broker
/// moved or down), the device restarts into the setup portal.
const PORTAL_AFTER_OFFLINE: Duration = Duration::from_secs(10 * 60);
/// Holding BOOT this long opens the setup portal.
const PORTAL_HOLD: Duration = Duration::from_secs(3);

/// How often a measurement is published.
const PUBLISH_INTERVAL: Duration = Duration::from_secs(30);
/// The distance is averaged over (at most) the last this many valid frames (~2.5 s at 100 Hz).
const WINDOW: usize = 256;
/// Fraction of the lowest and the highest samples dropped before averaging.
const TRIM: f32 = 0.25;

/// Release version (`1.2.3`) or `git describe` output for local builds, see build.rs.
const FW_VERSION: &str = env!("SNOWMETER_FW_VERSION");

// ---------------------------------------------------------------------------
// Shared state between tasks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Measurement {
    /// Interquartile mean distance of valid frames in the window.
    distance_cm: Option<f32>,
    amplitude: Option<u16>,
    temp_c: Option<f32>,
    /// Share of frames in the interval that passed validity checks.
    valid_pct: u8,
}

static MEASUREMENT: Signal<CriticalSectionRawMutex, Measurement> = Signal::new();
/// Latest enclosure reading from the SHT40; `None` if the last read failed.
static ENCLOSURE: Mutex<CriticalSectionRawMutex, Cell<Option<sht40::Reading>>> =
    Mutex::new(Cell::new(None));
/// An SHT40 answered at boot. Without one, the enclosure entities are removed from Home Assistant.
static ENCLOSURE_FITTED: AtomicBool = AtomicBool::new(false);
/// How often the SHT40 is read.
const ENCLOSURE_INTERVAL: Duration = Duration::from_secs(10);
/// Last Wi-Fi RSSI in dBm, 0 = unknown.
static RSSI: AtomicI32 = AtomicI32::new(0);
/// Whether an MQTT session is up.
static MQTT_CONNECTED: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 66320);
    // Wi-Fi alone uses most of the reclaimed region; add a second region from regular DRAM.
    esp_alloc::heap_allocator!(size: 72 * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    info!("snowmeter {FW_VERSION} starting");

    let mac = efuse::interface_mac_address(InterfaceMacAddress::Station);
    let mac = mac.as_bytes();
    let device_id: &'static str =
        Box::leak(format!("snowmeter_{:02x}{:02x}{:02x}", mac[3], mac[4], mac[5]).into_boxed_str());
    info!("device id: {device_id}");

    // --- Settings and OTA state -----------------------------------------------------
    let mut store = store::Store::new(FlashStorage::new(peripherals.FLASH));
    if let Some(store) = store.as_mut() {
        ota::boot_check(store);
    }
    let saved = store.as_mut().and_then(store::Store::load);
    let mut settings = saved.clone().or_else(compiled_settings);
    if let Some(s) = settings.as_mut() {
        fill_setup_network(s);
    }
    // Keep the setup network in flash, so firmware built without AP_PASSWORD (releases) has it.
    if let (Some(saved), Some(s), Some(store)) = (&saved, &settings, store.as_mut())
        && (saved.ap_name != s.ap_name || saved.ap_password != s.ap_password)
    {
        match store.save(s) {
            Ok(()) => info!("settings: setup network saved to flash"),
            Err(e) => warn!("settings: saving the setup network failed: {e}"),
        }
    }
    if let Some(store) = store {
        store::share(store);
    }
    let portal_requested = store::take_portal_request();

    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let controller = WifiController::new(peripherals.WIFI, Default::default())
        .expect("Failed to initialize Wi-Fi controller");

    let settings: &'static Settings = match settings {
        Some(s) if !portal_requested => {
            info!(
                "settings: {}",
                if saved.is_some() {
                    "saved in flash"
                } else {
                    "compiled-in defaults"
                }
            );
            Box::leak(Box::new(s))
        }
        s => {
            let configured = s.is_some();
            if !configured {
                info!("no Wi-Fi settings yet");
            }
            let current = s.unwrap_or_else(|| {
                let mut blank = Settings::default();
                fill_setup_network(&mut blank);
                blank
            });
            portal::run(spawner, controller, current, configured, device_id, seed).await
        }
    };

    // --- BOOT button: hold to open the setup portal ------------------------------
    let button = Input::new(
        peripherals.GPIO9,
        InputConfig::default().with_pull(Pull::Up),
    );
    spawner.spawn(button_task(button).expect("spawn button"));

    // --- TF-Luna --------------------------------------------------------------
    // Default TF-Luna settings: 115200 8N1, 100 Hz.
    let uart = Uart::new(peripherals.UART1, UartConfig::default())
        .expect("UART config")
        .with_rx(peripherals.GPIO20) // D7 <- TF-Luna TX
        .with_tx(peripherals.GPIO21) // D6 -> TF-Luna RX
        .into_async();
    spawner.spawn(sensor_task(uart).expect("spawn sensor"));

    // --- SHT40 (enclosure, optional) ---------------------------------------------
    let mut i2c = I2c::new(peripherals.I2C0, I2cConfig::default()) // 100 kHz
        .expect("I2C config")
        .with_sda(peripherals.GPIO6) // D4
        .with_scl(peripherals.GPIO7) // D5
        .into_async();
    if sht40_present(&mut i2c).await {
        ENCLOSURE_FITTED.store(true, Ordering::Relaxed);
        spawner.spawn(enclosure_task(i2c).expect("spawn enclosure"));
    } else {
        info!("SHT40: not found at 0x44, enclosure sensors disabled");
    }

    // --- Wi-Fi + network stack ---------------------------------------------------
    let station = Interface::station();
    let mut dhcp = DhcpConfig::default();
    dhcp.hostname = heapless::String::try_from(device_id).ok();

    // DHCP client, DNS client, MQTT, OTA download, one spare.
    static RESOURCES: StaticCell<StackResources<5>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        station,
        embassy_net::Config::dhcpv4(dhcp),
        RESOURCES.init(StackResources::new()),
        seed,
    );

    spawner.spawn(wifi_task(controller, settings).expect("spawn wifi"));
    spawner.spawn(net_task(runner).expect("spawn net"));
    spawner.spawn(mqtt_task(stack, device_id, settings).expect("spawn mqtt"));
    spawner.spawn(ota::ota_task(stack).expect("spawn ota"));

    // Offline watchdog: sampled, so short drops (reconnects) don't count.
    let mut online_at = Instant::now();
    loop {
        Timer::after(Duration::from_secs(30)).await;
        if MQTT_CONNECTED.load(Ordering::Relaxed) {
            online_at = Instant::now();
        } else if online_at.elapsed() >= PORTAL_AFTER_OFFLINE {
            if ota::pending() {
                error!("OTA: new firmware can't reach the MQTT broker, rolling back");
                Timer::after(Duration::from_millis(100)).await;
                store::with(|s| ota::roll_back(s));
            }
            warn!(
                "no connection to the MQTT broker for {} min: restarting into the setup portal",
                PORTAL_AFTER_OFFLINE.as_secs() / 60
            );
            Timer::after(Duration::from_millis(100)).await; // let the log out
            store::reboot_into_portal();
        }
    }
}

/// Fills in the setup network name and password from the build when the settings have none.
fn fill_setup_network(s: &mut Settings) {
    if let (true, Some(name)) = (s.ap_name.is_empty(), AP_NAME) {
        s.ap_name = name.into();
    }
    if let (true, Some(pw)) = (s.ap_password.is_empty(), AP_PASSWORD) {
        s.ap_password = pw.into();
    }
}

/// Called by esp-backtrace after a panic: restart instead of halting, so a device in the field
/// recovers, and a crashing update is rolled back (see `ota::boot_check`).
#[unsafe(no_mangle)]
fn custom_halt() -> ! {
    esp_hal::system::software_reset()
}

// ---------------------------------------------------------------------------
// BOOT button
// ---------------------------------------------------------------------------

/// Reboots into the setup portal when BOOT is held for [`PORTAL_HOLD`] and released.
/// Holding it while the board resets starts the ROM download mode instead, so this only
/// works while the firmware runs.
#[embassy_executor::task]
async fn button_task(button: Input<'static>) {
    const POLL: Duration = Duration::from_millis(50);
    let mut held = Duration::from_ticks(0);
    loop {
        Timer::after(POLL).await;
        if button.is_high() {
            held = Duration::from_ticks(0);
            continue;
        }
        held += POLL;
        if held >= PORTAL_HOLD {
            // GPIO9 is a strapping pin: restarting while it is low could enter download mode.
            info!("BOOT held: release it to restart into the setup portal");
            while button.is_low() {
                Timer::after(POLL).await;
            }
            Timer::after(Duration::from_millis(100)).await; // debounce, let the log out
            store::reboot_into_portal();
        }
    }
}

// ---------------------------------------------------------------------------
// Sensor
// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
async fn sensor_task(mut uart: Uart<'static, Async>) {
    let mut parser = tfluna::Parser::new();
    let mut distances = SampleWindow::<WINDOW>::new();
    let mut amplitudes = SampleWindow::<WINDOW>::new();
    let mut temp_c = None;
    let (mut frames, mut valid) = (0u32, 0u32);
    let mut buf = [0u8; 64];
    let mut next_report = Instant::now() + PUBLISH_INTERVAL;

    loop {
        let remaining = next_report
            .checked_duration_since(Instant::now())
            .unwrap_or(Duration::from_ticks(0));

        match with_timeout(remaining, uart.read_async(&mut buf)).await {
            Ok(Ok(n)) => {
                for &b in &buf[..n] {
                    if let Some(frame) = parser.push(b) {
                        frames += 1;
                        temp_c = Some(frame.temperature_c());
                        if frame.is_valid() {
                            valid += 1;
                            distances.push(frame.distance_cm);
                            amplitudes.push(frame.amplitude);
                        }
                    }
                }
            }
            // e.g. FIFO overflow; the parser resynchronises on its own.
            Ok(Err(e)) => warn!("UART error: {e:?}"),
            Err(_timeout) => {}
        }

        if Instant::now() >= next_report {
            let m = Measurement {
                distance_cm: distances.trimmed_mean(TRIM),
                amplitude: amplitudes.median(),
                temp_c,
                valid_pct: (valid * 100).checked_div(frames).unwrap_or(0) as u8,
            };
            if frames == 0 {
                warn!("no frames from TF-Luna - check wiring and 5 V supply");
            } else {
                info!(
                    "frames={frames} valid={valid} dist={:?} amp={:?} temp={:?} csum_err={}",
                    m.distance_cm,
                    m.amplitude,
                    m.temp_c,
                    parser.checksum_errors()
                );
            }
            MEASUREMENT.signal(m);

            distances.clear();
            amplitudes.clear();
            temp_c = None;
            frames = 0;
            valid = 0;
            next_report += PUBLISH_INTERVAL;
        }
    }
}

// ---------------------------------------------------------------------------
// Enclosure temperature / humidity
// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
async fn enclosure_task(mut i2c: I2c<'static, Async>) {
    info!("SHT40: polling every {} s", ENCLOSURE_INTERVAL.as_secs());
    let mut failures = 0u32;
    loop {
        let result = with_timeout(Duration::from_millis(200), read_sht40(&mut i2c))
            .await
            .unwrap_or(Err("I2C timeout (SDA/SCL stuck low? missing pull-ups?)"));
        match result {
            Ok(r) => {
                if failures > 0 || ENCLOSURE.lock(Cell::get).is_none() {
                    info!("SHT40: {:.2} C, {:.1} %RH", r.temperature_c, r.humidity_pct);
                }
                failures = 0;
                ENCLOSURE.lock(|c| c.set(Some(r)));
            }
            Err(e) => {
                // log the first failure, then every ~5 minutes
                if failures.is_multiple_of(30) {
                    warn!("SHT40: {e}");
                }
                failures = failures.wrapping_add(1);
                ENCLOSURE.lock(|c| c.set(None));
            }
        }
        Timer::after(ENCLOSURE_INTERVAL).await;
    }
}

/// Soft-resets the SHT40; it is fitted if it acknowledges. A few tries in case it is still powering up.
async fn sht40_present(i2c: &mut I2c<'static, Async>) -> bool {
    for _ in 0..3 {
        let reset = with_timeout(
            Duration::from_millis(200),
            i2c.write_async(sht40::ADDRESS, &[sht40::CMD_SOFT_RESET]),
        )
        .await;
        if matches!(reset, Ok(Ok(()))) {
            Timer::after(Duration::from_millis(2)).await; // soft reset takes up to 1 ms
            return true;
        }
        Timer::after(Duration::from_millis(20)).await;
    }
    false
}

async fn read_sht40(i2c: &mut I2c<'static, Async>) -> Result<sht40::Reading, &'static str> {
    i2c.write_async(sht40::ADDRESS, &[sht40::CMD_MEASURE_HIGH])
        .await
        .map_err(|_| "no response at 0x44 (wiring / pull-ups?)")?;
    Timer::after(Duration::from_millis(sht40::MEASURE_HIGH_DURATION_MS)).await;
    let mut buf = [0u8; 6];
    i2c.read_async(sht40::ADDRESS, &mut buf)
        .await
        .map_err(|_| "read failed")?;
    sht40::parse(&buf).map_err(|_| "CRC mismatch")
}

// ---------------------------------------------------------------------------
// Wi-Fi
// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
async fn wifi_task(mut controller: WifiController<'static>, settings: &'static Settings) {
    let ssid = settings.wifi_ssid.as_str();
    let auth = if settings.wifi_password.is_empty() {
        AuthenticationMethodConfig::Open
    } else {
        AuthenticationMethodConfig::Wpa2Personal(
            settings
                .wifi_password
                .as_str()
                .try_into()
                .expect("Wi-Fi password too long"),
        )
    };
    let config = WifiConfig::Station(
        StationConfig::default()
            .with_ssid(ssid.try_into().expect("SSID too long"))
            .with_authentication(auth),
    );
    controller.set_config(&config).expect("Wi-Fi config");

    loop {
        info!("connecting to Wi-Fi '{ssid}'");
        match controller.connect_async().await {
            Ok(_) => {
                info!("Wi-Fi connected");
                loop {
                    if let Ok(rssi) = controller.rssi() {
                        RSSI.store(rssi, Ordering::Relaxed);
                    }
                    match select(
                        controller.wait_for_disconnect_async(),
                        Timer::after(Duration::from_secs(30)),
                    )
                    .await
                    {
                        Either::First(_) => break,
                        Either::Second(()) => {}
                    }
                }
                RSSI.store(0, Ordering::Relaxed);
                warn!("Wi-Fi disconnected");
            }
            Err(e) => warn!("Wi-Fi connect failed: {e:?}"),
        }
        Timer::after(Duration::from_secs(5)).await;
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) -> ! {
    runner.run().await
}

// ---------------------------------------------------------------------------
// MQTT / Home Assistant
// ---------------------------------------------------------------------------

type Mqtt<'a, 'c, 's> = Client<'a, 'c, TcpSocket<'s>, AllocBuffer, 8, 4, 4, 1, 0, 0, 0>;

struct Topics {
    client_id: String,
    discovery: String,
    availability: String,
    state: String,
    ground_state: String,
    ground_set: String,
    tilt_state: String,
    tilt_set: String,
    calibrate: String,
    setup: String,
    firmware: String,
    firmware_set: String,
}

impl Topics {
    #[allow(
        clippy::large_stack_frames,
        reason = "mostly format! machinery, slightly over the threshold; called rarely"
    )]
    fn new(id: &str) -> Self {
        let base = format!("snowmeter/{id}");
        Self {
            client_id: String::from(id),
            discovery: format!("homeassistant/device/{id}/config"),
            availability: format!("{base}/status"),
            state: format!("{base}/state"),
            ground_state: format!("{base}/ground"),
            ground_set: format!("{base}/ground/set"),
            tilt_state: format!("{base}/tilt"),
            tilt_set: format!("{base}/tilt/set"),
            calibrate: format!("{base}/calibrate"),
            setup: format!("{base}/setup"),
            firmware: format!("{base}/firmware"),
            firmware_set: format!("{base}/firmware/set"),
        }
    }
}

/// State kept across MQTT reconnects.
#[derive(Default)]
struct App {
    /// Distance from sensor to bare ground (cm).
    ground_cm: Option<f32>,
    /// Beam angle from vertical (degrees); `None` until restored or set.
    tilt_deg: Option<f32>,
    last: Option<Measurement>,
}

#[embassy_executor::task]
async fn mqtt_task(stack: Stack<'static>, device_id: &'static str, settings: &'static Settings) {
    let topics = Topics::new(device_id);
    let mut app = App::default();

    loop {
        stack.wait_config_up().await;
        if let Some(cfg) = stack.config_v4() {
            info!("IP address: {}", cfg.address);
        }
        let result = mqtt_session(stack, settings, &topics, &mut app).await;
        MQTT_CONNECTED.store(false, Ordering::Relaxed);
        if let Err(e) = result {
            error!("MQTT session ended: {e}");
        }
        Timer::after(Duration::from_secs(5)).await;
    }
}

async fn resolve_broker(stack: Stack<'_>, host: &str) -> Result<IpAddress, &'static str> {
    if let Ok(ip) = Ipv4Addr::from_str(host) {
        return Ok(IpAddress::Ipv4(ip));
    }
    let addrs = stack
        .dns_query(host, DnsQueryType::A)
        .await
        .map_err(|_| "DNS lookup of the MQTT broker failed")?;
    addrs
        .first()
        .copied()
        .ok_or("DNS: no address for the MQTT broker")
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn mqtt_session(
    stack: Stack<'static>,
    cfg: &Settings,
    t: &Topics,
    app: &mut App,
) -> Result<(), &'static str> {
    let addr = resolve_broker(stack, &cfg.mqtt_host).await?;
    let port = cfg.mqtt_port;

    let mut rx_buf = vec![0u8; 1024];
    let mut tx_buf = vec![0u8; 2048];
    let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
    socket.set_timeout(Some(Duration::from_secs(150)));
    info!("connecting to MQTT broker {addr}:{port}");
    socket
        .connect((addr, port))
        .await
        .map_err(|_| "TCP connect to broker failed")?;

    let mut buffer = AllocBuffer;
    let mut client: Mqtt = Client::new(&mut buffer);

    let will = WillOptions::new(
        topic_name(&t.availability)?,
        MqttBinary::try_from("offline").map_err(|_| "will")?,
    )
    .at_least_once()
    .retain();
    let mut opts = ConnectOptions::new()
        .clean_start()
        .keep_alive(KeepAlive::Seconds(NonZero::new(120).unwrap()))
        .will(will);
    if !cfg.mqtt_user.is_empty() {
        opts = opts.user_name(MqttString::try_from(cfg.mqtt_user.as_str()).map_err(|_| "user")?);
    }
    if !cfg.mqtt_password.is_empty() {
        opts = opts
            .password(MqttBinary::try_from(cfg.mqtt_password.as_str()).map_err(|_| "password")?);
    }

    client
        .connect(
            socket,
            &opts,
            Some(MqttString::try_from(t.client_id.as_str()).map_err(|_| "client id")?),
        )
        .await
        .map_err(|e| {
            error!("MQTT connect: {e:?}");
            "MQTT connect failed (check credentials)"
        })?;
    info!(
        "MQTT connected, free heap {} KiB",
        esp_alloc::HEAP.free() / 1024
    );
    MQTT_CONNECTED.store(true, Ordering::Relaxed);
    ota::confirm();

    publish(&mut client, &t.discovery, &discovery_payload(t), true).await?;
    publish(&mut client, &t.availability, "online", true).await?;

    // Retained ground/tilt values (if any) arrive right after subscribing.
    for topic in [
        &t.ground_state,
        &t.ground_set,
        &t.tilt_state,
        &t.tilt_set,
        &t.calibrate,
        &t.setup,
        &t.firmware_set,
    ] {
        let filter = TopicFilter::new(MqttString::try_from(topic.as_str()).map_err(|_| "topic")?)
            .ok_or("bad topic filter")?;
        client
            .subscribe(filter, &SubscriptionOptions::new())
            .await
            .map_err(|_| "subscribe failed")?;
    }

    publish(&mut client, &t.firmware, &firmware_payload(), false).await?;

    loop {
        match select3(
            client.poll_header(),
            MEASUREMENT.wait(),
            ota::CHANGED.wait(),
        )
        .await
        {
            Either3::First(header) => {
                let header = header.map_err(|_| "connection lost")?;
                let event = client
                    .poll_body(header)
                    .await
                    .map_err(|_| "connection lost")?;
                if let Event::Publish(p) = event {
                    let Some(name) = p.topic.name() else { continue };
                    let topic: &str = AsRef::<MqttString>::as_ref(name).as_ref();
                    let payload = core::str::from_utf8(&p.message).unwrap_or("").trim();
                    handle_command(&mut client, t, app, topic, payload, p.retain).await?;
                }
            }
            Either3::Second(m) => {
                app.last = Some(m);
                if app.tilt_deg.is_none() {
                    // Nothing retained on the broker: default to vertical so HA shows a value.
                    app.tilt_deg = Some(0.0);
                    publish(&mut client, &t.tilt_state, "0.0", true).await?;
                }
                let depth = depth_cm(&m, app);
                publish(&mut client, &t.state, &state_payload(&m, depth), false).await?;
            }
            Either3::Third(()) => {
                publish(&mut client, &t.firmware, &firmware_payload(), false).await?
            }
        }
    }
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn handle_command(
    client: &mut Mqtt<'_, '_, '_>,
    t: &Topics,
    app: &mut App,
    topic: &str,
    payload: &str,
    retained: bool,
) -> Result<(), &'static str> {
    if topic == t.firmware_set {
        if retained {
            warn!("ignoring retained message on {topic}; clear it on the broker");
        } else if payload == "install" {
            ota::COMMAND.signal(ota::Command::Install);
        } else if payload == "check" {
            ota::COMMAND.signal(ota::Command::Check);
        } else {
            warn!("unknown firmware command '{payload}' (install, check)");
        }
        return Ok(());
    }
    if topic == t.setup {
        // A retained command would be delivered again after the restart, so ignore those.
        if retained {
            warn!("ignoring retained message on {topic}; clear it on the broker");
            return Ok(());
        }
        info!("setup portal requested over MQTT, restarting");
        publish(client, &t.availability, "offline", true).await?;
        Timer::after(Duration::from_millis(200)).await;
        store::reboot_into_portal();
    }
    if topic == t.ground_state {
        // Restored retained value (or our own echo).
        if let Ok(v) = payload.parse::<f32>() {
            if app.ground_cm != Some(v) {
                info!("ground distance restored: {v} cm");
            }
            app.ground_cm = Some(v);
        }
    } else if topic == t.ground_set {
        match payload.parse::<f32>() {
            Ok(v) if v > 0.0 => {
                info!("ground distance set to {v} cm");
                app.ground_cm = Some(v);
                publish(client, &t.ground_state, &format!("{v:.1}"), true).await?;
            }
            _ => warn!("invalid ground value '{payload}'"),
        }
    } else if topic == t.tilt_state {
        if let Some(v) = parse_tilt(payload) {
            if app.tilt_deg != Some(v) {
                info!("tilt restored: {v} deg");
            }
            app.tilt_deg = Some(v);
        }
    } else if topic == t.tilt_set {
        match parse_tilt(payload) {
            Some(v) => {
                info!("tilt set to {v} deg");
                app.tilt_deg = Some(v);
                publish(client, &t.tilt_state, &format!("{v:.1}"), true).await?;
            }
            None => warn!("invalid tilt value '{payload}' (0..={MAX_TILT_DEG})"),
        }
    } else if topic == t.calibrate {
        match app.last.and_then(|m| m.distance_cm) {
            Some(d) => {
                // round to what is stored on the broker, so a reboot restores the same value
                let d = libm::roundf(d * 10.0) / 10.0;
                info!("calibrated: ground distance = {d:.1} cm");
                app.ground_cm = Some(d);
                publish(client, &t.ground_state, &format!("{d:.1}"), true).await?;
            }
            None => warn!("calibrate requested but no valid distance measured yet"),
        }
    }
    Ok(())
}

fn parse_tilt(payload: &str) -> Option<f32> {
    payload
        .parse::<f32>()
        .ok()
        .filter(|v| (0.0..=MAX_TILT_DEG).contains(v))
}

fn depth_cm(m: &Measurement, app: &App) -> Option<f32> {
    Some(snow_depth_cm(
        app.ground_cm?,
        m.distance_cm?,
        app.tilt_deg.unwrap_or(0.0),
    ))
}

fn topic_name(topic: &str) -> Result<TopicName<'_>, &'static str> {
    TopicName::new(MqttString::try_from(topic).map_err(|_| "topic")?).ok_or("bad topic name")
}

async fn publish(
    client: &mut Mqtt<'_, '_, '_>,
    topic: &str,
    payload: &str,
    retain: bool,
) -> Result<(), &'static str> {
    let mut opts = PublicationOptions::new(TopicReference::Name(topic_name(topic)?));
    if retain {
        opts = opts.retain();
    }
    client
        .publish(&opts, Bytes::from(payload.as_bytes()))
        .await
        .map(|_| ())
        .map_err(|e| {
            warn!("publish to {topic} failed: {e:?}");
            "publish failed"
        })
}

fn opt<T: core::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| String::from("null"), |v| format!("{v}"))
}

/// State of the Home Assistant update entity.
fn firmware_payload() -> String {
    let st = ota::status();
    let latest = st.latest.as_deref().unwrap_or(FW_VERSION);
    let release_url =
        ota::release_url(latest).map_or_else(|| String::from("null"), |u| format!("\"{u}\""));
    format!(
        r#"{{"installed_version":"{FW_VERSION}","latest_version":"{latest}","title":"Snow meter firmware","release_url":{release_url},"in_progress":{},"update_percentage":{}}}"#,
        st.in_progress,
        opt(st.percent),
    )
}

fn state_payload(m: &Measurement, depth_cm: Option<f32>) -> String {
    let depth = opt(depth_cm.map(|d| format!("{d:.1}")));
    let rssi = match RSSI.load(Ordering::Relaxed) {
        0 => String::from("null"),
        r => format!("{r}"),
    };
    let enclosure = if ENCLOSURE_FITTED.load(Ordering::Relaxed) {
        let r = ENCLOSURE.lock(Cell::get);
        format!(
            r#","enc_temp":{},"enc_hum":{}"#,
            opt(r.map(|r| format!("{:.2}", r.temperature_c))),
            opt(r.map(|r| format!("{:.1}", r.humidity_pct))),
        )
    } else {
        String::new()
    };
    format!(
        r#"{{"depth":{depth},"distance":{},"amp":{},"temp":{},"valid":{},"rssi":{rssi}{enclosure}}}"#,
        opt(m.distance_cm.map(|d| format!("{d:.1}"))),
        opt(m.amplitude),
        opt(m.temp_c.map(|t| format!("{t:.1}"))),
        m.valid_pct,
    )
}

/// Home Assistant device-based MQTT discovery (HA 2024.11+).
fn discovery_payload(t: &Topics) -> String {
    const HEAD: &str = r#"{
"dev":{"ids":["@ID@"],"name":"Snow meter","mf":"DIY","mdl":"XIAO ESP32C3 + TF-Luna","sw":"@VER@"},
"o":{"name":"snowmeter-fw","sw":"@VER@"},
"avty_t":"@AVAIL@",
"cmps":{
"depth":{"p":"sensor","uniq_id":"@ID@_depth","name":"Snow depth","dev_cla":"distance","unit_of_meas":"cm","stat_cla":"measurement","sug_dsp_prc":1,"stat_t":"@STATE@","val_tpl":"{{ value_json.depth }}"},
"distance":{"p":"sensor","uniq_id":"@ID@_distance","name":"Distance","dev_cla":"distance","unit_of_meas":"cm","stat_cla":"measurement","ent_cat":"diagnostic","stat_t":"@STATE@","val_tpl":"{{ value_json.distance }}"},
"amp":{"p":"sensor","uniq_id":"@ID@_amp","name":"Signal strength","stat_cla":"measurement","ent_cat":"diagnostic","stat_t":"@STATE@","val_tpl":"{{ value_json.amp }}"},
"temp":{"p":"sensor","uniq_id":"@ID@_temp","name":"Sensor temperature","dev_cla":"temperature","unit_of_meas":"°C","stat_cla":"measurement","ent_cat":"diagnostic","stat_t":"@STATE@","val_tpl":"{{ value_json.temp }}"},
"valid":{"p":"sensor","uniq_id":"@ID@_valid","name":"Valid readings","unit_of_meas":"%","stat_cla":"measurement","ent_cat":"diagnostic","stat_t":"@STATE@","val_tpl":"{{ value_json.valid }}"},
"#;
    const ENCLOSURE: &str = r#"
"enc_temp":{"p":"sensor","uniq_id":"@ID@_enc_temp","name":"Enclosure temperature","dev_cla":"temperature","unit_of_meas":"°C","stat_cla":"measurement","sug_dsp_prc":1,"stat_t":"@STATE@","val_tpl":"{{ value_json.enc_temp }}"},
"enc_hum":{"p":"sensor","uniq_id":"@ID@_enc_hum","name":"Enclosure humidity","dev_cla":"humidity","unit_of_meas":"%","stat_cla":"measurement","sug_dsp_prc":0,"stat_t":"@STATE@","val_tpl":"{{ value_json.enc_hum }}"},
"#;
    // A component with only its platform removes an entity discovered earlier.
    const NO_ENCLOSURE: &str = r#""enc_temp":{"p":"sensor"},"enc_hum":{"p":"sensor"},"#;
    const TAIL: &str = r#"
"rssi":{"p":"sensor","uniq_id":"@ID@_rssi","name":"Wi-Fi signal","dev_cla":"signal_strength","unit_of_meas":"dBm","stat_cla":"measurement","ent_cat":"diagnostic","stat_t":"@STATE@","val_tpl":"{{ value_json.rssi }}"},
"ground":{"p":"number","uniq_id":"@ID@_ground","name":"Ground distance","dev_cla":"distance","unit_of_meas":"cm","min":10,"max":900,"step":0.5,"mode":"box","ent_cat":"config","stat_t":"@GROUND@","cmd_t":"@GROUND_SET@"},
"tilt":{"p":"number","uniq_id":"@ID@_tilt","name":"Sensor tilt","icon":"mdi:angle-acute","unit_of_meas":"°","min":0,"max":@MAX_TILT@,"step":0.5,"mode":"box","ent_cat":"config","stat_t":"@TILT@","cmd_t":"@TILT_SET@"},
"calibrate":{"p":"button","uniq_id":"@ID@_calibrate","name":"Calibrate ground (no snow!)","ent_cat":"config","cmd_t":"@CALIBRATE@"},
"setup":{"p":"button","uniq_id":"@ID@_setup","name":"Open setup portal","icon":"mdi:wifi-cog","ent_cat":"config","cmd_t":"@SETUP@"},
"firmware":{"p":"update","uniq_id":"@ID@_firmware","name":"Firmware","dev_cla":"firmware","ent_cat":"config","stat_t":"@FW@","cmd_t":"@FW_SET@","pl_inst":"install"},
"fw_check":{"p":"button","uniq_id":"@ID@_fw_check","name":"Check for firmware update","icon":"mdi:cloud-search","ent_cat":"diagnostic","cmd_t":"@FW_SET@","pl_prs":"check"}
}}"#;
    let max_tilt = format!("{MAX_TILT_DEG}");
    // One pass into one buffer sized exactly: a chain of `replace` calls keeps two copies of
    // the ~3.5 KB payload alive at every step and fragments the heap.
    const FITTED: [&str; 3] = [HEAD, ENCLOSURE, TAIL];
    const NOT_FITTED: [&str; 3] = [HEAD, NO_ENCLOSURE, TAIL];
    let parts: &[&str] = if ENCLOSURE_FITTED.load(Ordering::Relaxed) {
        &FITTED
    } else {
        &NOT_FITTED
    };
    let mut payload = String::with_capacity(expand(parts, t, &max_tilt, None));
    expand(parts, t, &max_tilt, Some(&mut payload));
    payload
}

/// Value of the discovery placeholder `@name@`.
fn placeholder<'a>(t: &'a Topics, max_tilt: &'a str, name: &str) -> Option<&'a str> {
    Some(match name {
        "ID" => &t.client_id,
        "VER" => FW_VERSION,
        "AVAIL" => &t.availability,
        "STATE" => &t.state,
        "GROUND_SET" => &t.ground_set,
        "GROUND" => &t.ground_state,
        "TILT_SET" => &t.tilt_set,
        "TILT" => &t.tilt_state,
        "MAX_TILT" => max_tilt,
        "CALIBRATE" => &t.calibrate,
        "SETUP" => &t.setup,
        "FW_SET" => &t.firmware_set,
        "FW" => &t.firmware,
        _ => return None,
    })
}

/// Writes `parts` into `out` with each `@name@` replaced by its [`placeholder`] value and
/// newlines dropped; returns the length. Run once without `out` to size the buffer, then to fill it.
fn expand(parts: &[&str], t: &Topics, max_tilt: &str, mut out: Option<&mut String>) -> usize {
    let mut len = 0;
    for mut rest in parts.iter().copied() {
        while let Some(c) = rest.chars().next() {
            let value = (c == '@')
                .then(|| rest[1..].find('@'))
                .flatten()
                .and_then(|end| Some((placeholder(t, max_tilt, &rest[1..=end])?, end + 2)));
            let (piece, used) = if c == '\n' {
                ("", 1)
            } else if let Some(v) = value {
                v
            } else {
                (&rest[..c.len_utf8()], c.len_utf8())
            };
            len += piece.len();
            if let Some(out) = out.as_mut() {
                out.push_str(piece);
            }
            rest = &rest[used..];
        }
    }
    len
}

// ---------------------------------------------------------------------------
// const helpers for the compile-time config
// ---------------------------------------------------------------------------

const fn non_empty(v: Option<&'static str>) -> Option<&'static str> {
    match v {
        Some(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

const fn parse_port(v: Option<&str>) -> u16 {
    let Some(s) = v else {
        return snowmeter_core::settings::DEFAULT_MQTT_PORT;
    };
    let b = s.as_bytes();
    if b.is_empty() {
        return snowmeter_core::settings::DEFAULT_MQTT_PORT;
    }
    let mut i = 0;
    let mut n: u32 = 0;
    while i < b.len() {
        assert!(b[i].is_ascii_digit(), "MQTT_PORT must be a number");
        n = n * 10 + (b[i] - b'0') as u32;
        assert!(n <= 65535, "MQTT_PORT out of range");
        i += 1;
    }
    n as u16
}
