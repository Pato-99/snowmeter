//! Wi-Fi setup portal: a WPA2 access point with a DHCP server, a DNS server that answers
//! every name with our address, and a small HTTP server with the settings form.
//!
//! Phones check for internet access by fetching a known URL. The fake DNS answer sends that
//! request here and we answer with a redirect, so the phone shows the "sign in to network"
//! page on its own. Saving the form writes the settings to flash and reboots.

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::atomic::{AtomicU32, Ordering},
};

use edge_dhcp::{
    Options, Packet,
    server::{Server, ServerOptions},
};
use embassy_executor::Spawner;
use embassy_net::{
    IpListenEndpoint, Ipv4Cidr, Stack, StackResources, StaticConfigV4,
    tcp::TcpSocket,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write as _;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config as WifiConfig, Interface, WifiController,
    ap::AccessPointConfig, scan::ScanConfig, sta::StationConfig,
};
use log::{info, warn};
use snowmeter_core::{
    portal::{dns_reply, html_escape, parse_request, settings_from_form},
    settings::{DEFAULT_AP_NAME, DEFAULT_MQTT_PORT, Settings},
};
use static_cell::StaticCell;

use crate::store;

pub const AP_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 4, 1);
const PORTAL_URL: &str = "http://192.168.4.1/";
/// The portal reboots into normal mode after this long without an HTTP request.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Parallel HTTP connections (phones open several at once).
const HTTP_SOCKETS: usize = 3;
/// Most networks listed in the form.
const MAX_NETWORKS: usize = 20;

/// Time of the last HTTP request, in seconds since boot.
static LAST_ACTIVITY: AtomicU32 = AtomicU32::new(0);

struct Shared {
    device_id: &'static str,
    ap_ssid: String,
    /// Current settings; without saved ones only the setup network fields are filled in.
    current: Settings,
    /// Whether Wi-Fi/MQTT settings exist (saved or compiled in).
    configured: bool,
    /// Network names found by the scan, strongest first.
    networks: Vec<String>,
}

/// Runs the setup portal; never returns (saving or the idle timeout reboots). The network
/// name and password come from `current.ap_name` / `current.ap_password`; without a password
/// the network is open.
#[allow(
    clippy::large_stack_frames,
    reason = "runs once from main, which has ample stack"
)]
pub async fn run(
    spawner: Spawner,
    mut controller: WifiController<'static>,
    current: Settings,
    configured: bool,
    device_id: &'static str,
    seed: u64,
) -> ! {
    let networks = scan(&mut controller).await;

    let name = if current.ap_name.is_empty() {
        DEFAULT_AP_NAME
    } else {
        &current.ap_name
    };
    let ap_ssid = format!("{name}-{}", &device_id[device_id.len() - 6..]);
    let auth = if current.ap_password.is_empty() {
        warn!("setup portal: no setup network password set (AP_PASSWORD), the network is OPEN");
        AuthenticationMethodConfig::Open
    } else {
        AuthenticationMethodConfig::Wpa2Personal(
            current
                .ap_password
                .as_str()
                .try_into()
                .expect("AP password too long"),
        )
    };
    let config = WifiConfig::AccessPoint(
        AccessPointConfig::default()
            .with_ssid(ap_ssid.as_str().try_into().expect("AP name too long"))
            .with_authentication(auth),
    );
    controller.set_config(&config).expect("access point config");
    info!("setup portal: join Wi-Fi '{ap_ssid}' and open {PORTAL_URL}");

    // DHCP server + DNS server + HTTP, plus the DNS client socket embassy-net adds itself.
    static RESOURCES: StaticCell<StackResources<{ HTTP_SOCKETS + 3 }>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        Interface::access_point(),
        embassy_net::Config::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(AP_IP, 24),
            gateway: None,
            dns_servers: heapless::Vec::new(),
        }),
        RESOURCES.init(StackResources::new()),
        seed,
    );

    static SHARED: StaticCell<Shared> = StaticCell::new();
    let shared = SHARED.init(Shared {
        device_id,
        ap_ssid,
        current,
        configured,
        networks,
    });

    spawner.spawn(crate::net_task(runner).expect("spawn net"));
    spawner.spawn(dhcp_task(stack).expect("spawn dhcp"));
    spawner.spawn(dns_task(stack).expect("spawn dns"));
    for _ in 0..HTTP_SOCKETS {
        spawner.spawn(http_task(stack, shared).expect("spawn http"));
    }

    touch();
    loop {
        Timer::after(Duration::from_secs(10)).await;
        let idle = now_secs().saturating_sub(LAST_ACTIVITY.load(Ordering::Relaxed));
        if u64::from(idle) >= IDLE_TIMEOUT.as_secs() {
            info!("setup portal: idle for {} min, restarting", idle / 60);
            Timer::after(Duration::from_millis(100)).await; // let the log out
            esp_hal::system::software_reset();
        }
    }
}

/// Seconds since boot (no 64-bit atomics on the ESP32-C3; u32 seconds last 136 years).
fn now_secs() -> u32 {
    Instant::now().as_secs() as u32
}

fn touch() {
    LAST_ACTIVITY.store(now_secs(), Ordering::Relaxed);
}

/// Lists nearby networks for the form. Scanning needs station mode, so it runs before the AP starts.
#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn scan(controller: &mut WifiController<'static>) -> Vec<String> {
    if let Err(e) = controller.set_config(&WifiConfig::Station(StationConfig::default())) {
        warn!("setup portal: cannot start station mode for the scan: {e:?}");
        return Vec::new();
    }
    let mut found = match controller.scan_async(&ScanConfig::default()).await {
        Ok(found) => found,
        Err(e) => {
            warn!("setup portal: Wi-Fi scan failed: {e:?}");
            return Vec::new();
        }
    };
    found.sort_by_key(|ap| core::cmp::Reverse(ap.signal_strength));
    let mut names: Vec<String> = Vec::new();
    for ap in &found {
        let name = ap.ssid.as_str();
        if !name.is_empty() && !names.iter().any(|n| n == name) && names.len() < MAX_NETWORKS {
            names.push(String::from(name));
        }
    }
    info!("setup portal: found {} networks", names.len());
    names
}

// ---------------------------------------------------------------------------
// DHCP and DNS
// ---------------------------------------------------------------------------

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
async fn dhcp_task(stack: Stack<'static>) {
    let (mut rx_meta, mut tx_meta) = ([PacketMetadata::EMPTY; 4], [PacketMetadata::EMPTY; 4]);
    let (mut rx_buf, mut tx_buf) = (vec![0u8; 1536], vec![0u8; 1536]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(67).expect("bind DHCP port");

    let mut server = Server::<_, 8>::new(|| Instant::now().as_secs(), AP_IP);
    let mut gateway = [AP_IP; 1];
    let mut options = ServerOptions::new(AP_IP, Some(&mut gateway));
    let dns = [AP_IP];
    options.dns = &dns;
    options.lease_duration_secs = 3600;

    let mut packet = vec![0u8; 1536];
    let mut reply_buf = vec![0u8; 1536];
    loop {
        let Ok((n, _from)) = socket.recv_from(&mut packet).await else {
            continue;
        };
        let Ok(request) = Packet::decode(&packet[..n]) else {
            continue;
        };
        let mut opt_buf = Options::buf();
        let Some(reply) = server.handle_request(&mut opt_buf, &options, &request) else {
            continue;
        };
        let Ok(bytes) = reply.encode(&mut reply_buf) else {
            continue;
        };
        // Clients without an address can only receive a broadcast.
        let to = SocketAddrV4::new(Ipv4Addr::BROADCAST, 68);
        if let Err(e) = socket.send_to(bytes, to).await {
            warn!("DHCP reply failed: {e:?}");
        } else if reply.yiaddr != Ipv4Addr::UNSPECIFIED {
            info!("DHCP: offered/acked {}", reply.yiaddr);
        }
    }
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task]
async fn dns_task(stack: Stack<'static>) {
    let (mut rx_meta, mut tx_meta) = ([PacketMetadata::EMPTY; 8], [PacketMetadata::EMPTY; 8]);
    let (mut rx_buf, mut tx_buf) = (vec![0u8; 1024], vec![0u8; 1024]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket
        .bind(IpListenEndpoint {
            addr: None,
            port: 53,
        })
        .expect("bind DNS port");

    let mut query = vec![0u8; 512];
    let mut reply = vec![0u8; 512];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut query).await else {
            continue;
        };
        if let Some(len) = dns_reply(&query[..n], AP_IP.octets(), &mut reply) {
            let _ = socket.send_to(&reply[..len], from.endpoint).await;
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

enum After {
    Nothing,
    Reboot,
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
#[embassy_executor::task(pool_size = HTTP_SOCKETS)]
async fn http_task(stack: Stack<'static>, shared: &'static Shared) {
    let (mut rx_buf, mut tx_buf) = (vec![0u8; 1536], vec![0u8; 2048]);
    let mut request = vec![0u8; 2048];
    loop {
        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        socket.set_timeout(Some(Duration::from_secs(10)));
        if socket.accept(80).await.is_err() {
            continue;
        }
        touch();
        let after = match handle(&mut socket, &mut request, shared).await {
            Ok(after) => after,
            Err(e) => {
                warn!("HTTP: {e}");
                After::Nothing
            }
        };
        socket.close();
        let _ = with_timeout(Duration::from_secs(2), socket.flush()).await;
        drop(socket);
        if let After::Reboot = after {
            info!("settings saved, restarting");
            Timer::after(Duration::from_secs(1)).await;
            esp_hal::system::software_reset();
        }
    }
}

#[allow(
    clippy::large_stack_frames,
    reason = "async state lives in the statically allocated task future; the main stack has ample room"
)]
async fn handle(
    socket: &mut TcpSocket<'_>,
    buf: &mut [u8],
    shared: &Shared,
) -> Result<After, &'static str> {
    // Read the head, then the body announced by Content-Length.
    let mut len = 0;
    let req = loop {
        if len == buf.len() {
            return Err("request head too large");
        }
        let n = socket
            .read(&mut buf[len..])
            .await
            .map_err(|_| "read failed")?;
        if n == 0 {
            return Err("connection closed");
        }
        len += n;
        if let Some(r) = parse_request(&buf[..len])? {
            break r;
        }
    };
    let (header_len, content_length) = (req.header_len, req.content_length);
    let local = req.host.is_none_or(|h| h == "192.168.4.1");
    let route = (String::from(req.method), String::from(req.path));

    if !local {
        // Connectivity checks of phones and laptops land here: send them to the portal.
        return respond(
            socket,
            "302 Found",
            &[("Location", PORTAL_URL)],
            "text/plain",
            "",
        )
        .await;
    }
    match (route.0.as_str(), route.1.as_str()) {
        ("GET" | "HEAD", "/") => {
            let page = form_page(shared, &shared.current, None);
            respond(socket, "200 OK", &[], "text/html; charset=utf-8", &page).await
        }
        ("POST", "/save") => {
            let total = header_len + content_length;
            if total > buf.len() {
                return respond(
                    socket,
                    "413 Content Too Large",
                    &[],
                    "text/plain",
                    "form too large",
                )
                .await;
            }
            while len < total {
                let n = socket
                    .read(&mut buf[len..total])
                    .await
                    .map_err(|_| "read failed")?;
                if n == 0 {
                    return Err("connection closed");
                }
                len += n;
            }
            let body =
                core::str::from_utf8(&buf[header_len..total]).map_err(|_| "form is not UTF-8")?;
            match settings_from_form(body, Some(&shared.current)).and_then(|s| save(&s).map(|()| s))
            {
                Ok(s) => {
                    info!(
                        "settings saved: Wi-Fi '{}', MQTT {}:{}",
                        s.wifi_ssid, s.mqtt_host, s.mqtt_port
                    );
                    let page = saved_page(&s);
                    respond(socket, "200 OK", &[], "text/html; charset=utf-8", &page).await?;
                    Ok(After::Reboot)
                }
                Err(e) => {
                    warn!("settings rejected: {e}");
                    // Show the form again with the submitted values (passwords are not sent back).
                    let submitted = submitted_values(body);
                    let page = form_page(shared, &submitted, Some(e));
                    respond(
                        socket,
                        "400 Bad Request",
                        &[],
                        "text/html; charset=utf-8",
                        &page,
                    )
                    .await
                }
            }
        }
        _ => respond(socket, "404 Not Found", &[], "text/plain", "not found").await,
    }
}

fn save(settings: &Settings) -> Result<(), &'static str> {
    store::with(|s| s.save(settings)).unwrap_or(Err("this device has no settings partition"))
}

/// The submitted fields, for showing the form again after an error.
fn submitted_values(body: &str) -> Settings {
    let field = |key| snowmeter_core::portal::form_value(body, key).unwrap_or_default();
    Settings {
        wifi_ssid: field("ssid"),
        wifi_password: String::new(),
        mqtt_host: field("host"),
        mqtt_port: field("port").trim().parse().unwrap_or(0),
        mqtt_user: field("user"),
        mqtt_password: String::new(),
        ap_name: field("apname"),
        ap_password: String::new(),
    }
}

async fn respond(
    socket: &mut TcpSocket<'_>,
    status: &str,
    headers: &[(&str, &str)],
    content_type: &str,
    body: &str,
) -> Result<After, &'static str> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    socket
        .write_all(head.as_bytes())
        .await
        .map_err(|_| "write failed")?;
    socket
        .write_all(body.as_bytes())
        .await
        .map_err(|_| "write failed")?;
    Ok(After::Nothing)
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

const STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:28rem;margin:0 auto;padding:1rem;color:#1d2330}\
h1{font-size:1.4rem;margin-bottom:.2rem}p.id{color:#5b6475;margin-top:0;font-size:.9rem}\
fieldset{border:1px solid #c9cfda;border-radius:.5rem;margin:1rem 0;padding:.6rem 1rem 1rem}\
legend{font-weight:600;padding:0 .3rem}label{display:block;margin-top:.7rem;font-size:.9rem}\
input{box-sizing:border-box;width:100%;padding:.55rem;margin-top:.2rem;font-size:1rem;border:1px solid #9aa3b5;border-radius:.35rem}\
small{color:#5b6475}button{width:100%;padding:.75rem;font-size:1.05rem;border:0;border-radius:.4rem;background:#1f5fbf;color:#fff}\
.err{background:#fde8e8;border:1px solid #d33;border-radius:.4rem;padding:.6rem}";

#[allow(
    clippy::large_stack_frames,
    reason = "mostly format! machinery, slightly over the threshold; called rarely"
)]
fn form_page(shared: &Shared, values: &Settings, error: Option<&str>) -> String {
    let port = if values.mqtt_port == 0 {
        DEFAULT_MQTT_PORT
    } else {
        values.mqtt_port
    };
    let keep = if shared.configured {
        "leave empty to keep the saved one"
    } else {
        ""
    };
    let wifi_pw_hint = if shared.configured {
        "Leave empty to keep the saved password. Empty for an open network."
    } else {
        "Empty for an open network."
    };
    let (ap_keep, ap_required) = if shared.current.ap_password.is_empty() {
        ("8 to 63 characters", " required minlength=8")
    } else {
        ("leave empty to keep the current one", " minlength=8")
    };
    let networks: String = shared
        .networks
        .iter()
        .map(|n| format!("<option value=\"{}\">", html_escape(n)))
        .collect();
    let error = error
        .map(|e| format!("<p class=err>{}</p>", html_escape(e)))
        .unwrap_or_default();

    format!(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8>\
<meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Snow meter setup</title>\
<style>{STYLE}</style></head><body><h1>Snow meter setup</h1><p class=id>{id} · firmware {ver} · network {ap}</p>{error}\
<form method=post action=/save>\
<fieldset><legend>Wi-Fi</legend>\
<label>Network name<input name=ssid list=nets required maxlength=32 value=\"{ssid}\" autocomplete=off autocapitalize=none></label>\
<datalist id=nets>{networks}</datalist>\
<label>Password<input name=pass type=password maxlength=64 placeholder=\"{keep}\" autocomplete=off></label>\
<small>{wifi_pw_hint}</small></fieldset>\
<fieldset><legend>MQTT broker</legend>\
<label>Address<input name=host required maxlength=253 value=\"{host}\" placeholder=\"192.168.1.10\" autocapitalize=none></label>\
<small>IPv4 address or DNS name. mDNS .local names don't work.</small>\
<label>Port<input name=port type=number min=1 max=65535 value=\"{port}\"></label>\
<label>User<input name=user maxlength=64 value=\"{user}\" placeholder=\"none\" autocapitalize=none autocomplete=off></label>\
<label>Password<input name=mqpass type=password maxlength=64 placeholder=\"{keep}\" autocomplete=off></label>\
</fieldset>\
<fieldset><legend>Setup network</legend>\
<label>Name<input name=apname maxlength=25 value=\"{apname}\" placeholder=\"{DEFAULT_AP_NAME}\" autocapitalize=none autocomplete=off></label>\
<small>The device adds -{suffix}.</small>\
<label>Password<input name=appass type=password maxlength=63{ap_required} placeholder=\"{ap_keep}\" autocomplete=new-password></label>\
</fieldset><button>Save and restart</button></form></body></html>",
        id = shared.device_id,
        ver = crate::FW_VERSION,
        ap = html_escape(&shared.ap_ssid),
        suffix = &shared.device_id[shared.device_id.len() - 6..],
        ssid = html_escape(&values.wifi_ssid),
        host = html_escape(&values.mqtt_host),
        user = html_escape(&values.mqtt_user),
        apname = html_escape(&values.ap_name),
    )
}

fn saved_page(s: &Settings) -> String {
    format!(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8>\
<meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Saved</title>\
<style>{STYLE}</style></head><body><h1>Saved</h1>\
<p>The snow meter restarts and connects to <b>{ssid}</b>. This setup network disappears now, \
so your phone switches back to its usual Wi-Fi.</p>\
<p>If it can't reach the MQTT broker within 10 minutes, it opens this setup network again.</p></body></html>",
        ssid = html_escape(&s.wifi_ssid),
    )
}
