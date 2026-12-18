//! Protocol helpers for the Wi-Fi setup portal: a minimal HTTP request parser,
//! `application/x-www-form-urlencoded` decoding, HTML escaping and a DNS server that
//! answers every name with the portal's address (that is what makes it "captive").

use alloc::string::String;
use alloc::vec::Vec;

use crate::settings::{DEFAULT_MQTT_PORT, Settings};

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub method: &'a str,
    /// Path without the query string.
    pub path: &'a str,
    /// `Host` header, without the port.
    pub host: Option<&'a str>,
    pub content_length: usize,
    /// Length of the request line and the headers, including the blank line.
    pub header_len: usize,
}

/// Parses the request head once `buf` holds all of it; `Ok(None)` means "read more".
pub fn parse_request(buf: &[u8]) -> Result<Option<Request<'_>>, &'static str> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = core::str::from_utf8(&buf[..end]).map_err(|_| "non-UTF-8 request head")?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err("bad request line");
    };
    let path = target.split('?').next().unwrap_or(target);

    let mut host = None;
    let mut content_length = 0;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            host = Some(value.split(':').next().unwrap_or(value));
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().map_err(|_| "bad Content-Length")?;
        }
    }
    Ok(Some(Request { method, path, host, content_length, header_len: end + 4 }))
}

// ---------------------------------------------------------------------------
// Forms and HTML
// ---------------------------------------------------------------------------

/// Decodes one urlencoded component (`+` = space, `%XX`); `None` if malformed or not UTF-8.
pub fn url_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = core::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Returns the decoded value of `key` from a urlencoded body.
pub fn form_value(body: &str, key: &str) -> Option<String> {
    body.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (url_decode(k)? == key).then(|| url_decode(v)).flatten()
    })
}

/// Builds new settings from the submitted setup form (fields `ssid`, `pass`, `host`, `port`,
/// `user`, `mqpass`, `apname`, `appass`).
///
/// An empty password field keeps the stored password, as long as it still belongs to the same
/// network (same SSID) or the same broker account (same host and user). That way the page never
/// has to send passwords back to the browser. An empty setup network password keeps the current
/// one; if there is none yet, one must be entered.
pub fn settings_from_form(body: &str, current: Option<&Settings>) -> Result<Settings, &'static str> {
    let field = |key| form_value(body, key).ok_or("incomplete form");
    let wifi_ssid = field("ssid")?;
    let mut wifi_password = field("pass")?;
    let mqtt_host = String::from(field("host")?.trim());
    let port = field("port")?;
    let port = port.trim();
    let mqtt_port = if port.is_empty() {
        DEFAULT_MQTT_PORT
    } else {
        port.parse().map_err(|_| "MQTT port must be 1 to 65535.")?
    };
    let mqtt_user = String::from(field("user")?.trim());
    let mut mqtt_password = field("mqpass")?;
    let ap_name = String::from(field("apname")?.trim());
    let mut ap_password = field("appass")?;

    if let Some(cur) = current {
        if wifi_password.is_empty() && wifi_ssid == cur.wifi_ssid {
            wifi_password.clone_from(&cur.wifi_password);
        }
        if mqtt_password.is_empty() && mqtt_host == cur.mqtt_host && mqtt_user == cur.mqtt_user {
            mqtt_password.clone_from(&cur.mqtt_password);
        }
        if ap_password.is_empty() {
            ap_password.clone_from(&cur.ap_password);
        }
    }
    if ap_password.is_empty() {
        return Err("Set a password for the setup network (8 to 63 characters).");
    }
    let s = Settings {
        wifi_ssid,
        wifi_password,
        mqtt_host,
        mqtt_port,
        mqtt_user,
        mqtt_password,
        ap_name,
        ap_password,
    };
    s.validate()?;
    Ok(s)
}

/// Escapes text for use in HTML element content and in double-quoted attributes.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DNS
// ---------------------------------------------------------------------------

const DNS_HEADER_LEN: usize = 12;
const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;
/// Short, so phones don't keep the fake answers after they leave the portal network.
const ANSWER_TTL_S: u32 = 10;

/// Builds the reply to a DNS `query`: an A record pointing at `ip` for any A/IN question,
/// an empty NOERROR answer for other record types (e.g. AAAA). Returns the reply length,
/// or `None` if the packet should be ignored.
pub fn dns_reply(query: &[u8], ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let header = query.get(..DNS_HEADER_LEN)?;
    let flags = u16::from_be_bytes([header[2], header[3]]);
    let qdcount = u16::from_be_bytes([header[4], header[5]]);
    let opcode = (flags >> 11) & 0xF;
    if flags & 0x8000 != 0 || opcode != 0 || qdcount != 1 {
        return None; // a response, not a standard query, or several questions
    }

    // question: labels until a zero byte, then QTYPE and QCLASS
    let mut pos = DNS_HEADER_LEN;
    loop {
        let len = *query.get(pos)? as usize;
        if len & 0xC0 != 0 {
            return None; // compression pointers are not valid in a query name
        }
        pos += 1 + len;
        if len == 0 {
            break;
        }
    }
    let qtype = u16::from_be_bytes([*query.get(pos)?, *query.get(pos + 1)?]);
    let qclass = u16::from_be_bytes([*query.get(pos + 2)?, *query.get(pos + 3)?]);
    let question_end = pos + 4;
    let answer = qtype == TYPE_A && qclass == CLASS_IN;

    let answer_len = if answer { 16 } else { 0 };
    let total = question_end + answer_len;
    let out = out.get_mut(..total)?;
    out[..question_end].copy_from_slice(&query[..question_end]);
    // QR=1, keep opcode and RD, AA=1, RA=1, RCODE=0
    let reply_flags = 0x8000 | 0x0400 | (flags & 0x0100) | 0x0080;
    out[2..4].copy_from_slice(&u16::to_be_bytes(reply_flags));
    out[6..8].copy_from_slice(&u16::to_be_bytes(u16::from(answer))); // ANCOUNT
    out[8..12].fill(0); // NSCOUNT, ARCOUNT (drops any EDNS OPT record of the query)
    if answer {
        let a = &mut out[question_end..];
        a[0..2].copy_from_slice(&[0xC0, DNS_HEADER_LEN as u8]); // pointer to the question name
        a[2..4].copy_from_slice(&TYPE_A.to_be_bytes());
        a[4..6].copy_from_slice(&CLASS_IN.to_be_bytes());
        a[6..10].copy_from_slice(&ANSWER_TTL_S.to_be_bytes());
        a[10..12].copy_from_slice(&4u16.to_be_bytes());
        a[12..16].copy_from_slice(&ip);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_head() {
        let raw = b"POST /save?x=1 HTTP/1.1\r\nHost: 192.168.4.1:80\r\ncontent-length: 12\r\n\r\nssid=a&pw=b";
        let r = parse_request(raw).unwrap().unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.path, "/save");
        assert_eq!(r.host, Some("192.168.4.1"));
        assert_eq!(r.content_length, 12);
        assert_eq!(&raw[r.header_len..], b"ssid=a&pw=b");

        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nHost: x"), Ok(None));
        assert!(parse_request(b"GARBAGE\r\n\r\n").is_err());
        assert!(parse_request(b"GET / HTTP/1.1\r\nContent-Length: lots\r\n\r\n").is_err());
    }

    #[test]
    fn urlencoded() {
        assert_eq!(url_decode("a+b%20c%C3%A4%2B").as_deref(), Some("a b cä+"));
        assert_eq!(url_decode("%zz"), None);
        assert_eq!(url_decode("%4"), None);
        assert_eq!(url_decode("%FF"), None); // not UTF-8

        let body = "ssid=My+Net&pass=p%26ss%3Dword&empty=&flag";
        assert_eq!(form_value(body, "ssid").as_deref(), Some("My Net"));
        assert_eq!(form_value(body, "pass").as_deref(), Some("p&ss=word"));
        assert_eq!(form_value(body, "empty").as_deref(), Some(""));
        assert_eq!(form_value(body, "flag").as_deref(), Some(""));
        assert_eq!(form_value(body, "missing"), None);
    }

    fn current() -> Settings {
        Settings {
            wifi_ssid: "home".into(),
            wifi_password: "wifisecret".into(),
            mqtt_host: "10.0.0.2".into(),
            mqtt_port: 1883,
            mqtt_user: "snow".into(),
            mqtt_password: "mqttsecret".into(),
            ap_name: "snowmeter".into(),
            ap_password: "portalpass".into(),
        }
    }

    #[test]
    fn form_keeps_passwords_when_left_empty() {
        let body = "ssid=home&pass=&host=10.0.0.2&port=&user=snow&mqpass=&apname=snowmeter&appass=";
        assert_eq!(settings_from_form(body, Some(&current())), Ok(current()));
    }

    #[test]
    fn form_drops_passwords_for_other_network_or_account() {
        let body = "ssid=cabin&pass=&host=10.0.0.3&port=1884&user=snow&mqpass=&apname=cabin&appass=newportal";
        let s = settings_from_form(body, Some(&current())).unwrap();
        assert_eq!(s.wifi_ssid, "cabin");
        assert_eq!(s.wifi_password, ""); // open network
        assert_eq!(s.mqtt_port, 1884);
        assert_eq!(s.mqtt_password, "");
        assert_eq!((s.ap_name.as_str(), s.ap_password.as_str()), ("cabin", "newportal"));

        let body = "ssid=home&pass=&host=10.0.0.2&port=&user=other&mqpass=&apname=&appass=";
        assert_eq!(settings_from_form(body, Some(&current())).unwrap().mqtt_password, "");
    }

    #[test]
    fn form_new_values_and_errors() {
        let body = "ssid=My+Net&pass=n%26wpass1&host=+broker.lan+&port=+1883+&user=&mqpass=&apname=&appass=portal123";
        let s = settings_from_form(body, None).unwrap();
        assert_eq!(s.ap_name, ""); // default name
        assert_eq!(s.wifi_ssid, "My Net");
        assert_eq!(s.wifi_password, "n&wpass1");
        assert_eq!(s.mqtt_host, "broker.lan");

        let ap = "&apname=&appass=portal123";
        assert!(settings_from_form("ssid=a", None).is_err());
        assert!(settings_from_form(&format!("ssid=a&pass=&host=h&port=99999&user=&mqpass={ap}"), None).is_err());
        assert!(settings_from_form(&format!("ssid=a&pass=short&host=h&port=&user=&mqpass={ap}"), None).is_err());
        assert!(settings_from_form(&format!("ssid=&pass=&host=h&port=&user=&mqpass={ap}"), None).is_err());
        // no portal password stored and none entered
        assert!(settings_from_form("ssid=a&pass=&host=h&port=&user=&mqpass=&apname=&appass=", None).is_err());
    }

    #[test]
    fn escaping() {
        assert_eq!(html_escape(r#"<a href="x">'&'</a>"#), "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;");
    }

    /// Query for `name` with the given type, as a phone would send it (RD set, EDNS OPT record).
    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&CLASS_IN.to_be_bytes());
        q.extend_from_slice(&[0, 0, 41, 0x10, 0, 0, 0, 0, 0, 0, 0]); // OPT
        q
    }

    #[test]
    fn dns_a_record() {
        let q = query("connectivitycheck.gstatic.com", TYPE_A);
        let mut out = [0u8; 512];
        let n = dns_reply(&q, [192, 168, 4, 1], &mut out).unwrap();
        let r = &out[..n];
        let qend = q.len() - 11;
        assert_eq!(&r[..2], &[0xAB, 0xCD]); // id
        assert_eq!(&r[2..4], &[0x85, 0x80]); // QR AA RD RA
        assert_eq!(&r[4..12], &[0, 1, 0, 1, 0, 0, 0, 0]);
        assert_eq!(&r[12..qend], &q[12..qend]); // question echoed
        assert_eq!(&r[qend..], &[0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 10, 0, 4, 192, 168, 4, 1]);
    }

    #[test]
    fn dns_other_types_get_empty_answer() {
        let q = query("example.com", 28); // AAAA
        let mut out = [0u8; 512];
        let n = dns_reply(&q, [192, 168, 4, 1], &mut out).unwrap();
        assert_eq!(n, q.len() - 11);
        assert_eq!(&out[6..8], &[0, 0]);
    }

    #[test]
    fn dns_ignores_bad_packets() {
        let mut out = [0u8; 512];
        let ip = [192, 168, 4, 1];
        assert_eq!(dns_reply(&[0; 5], ip, &mut out), None);
        let mut response = query("a.b", TYPE_A);
        response[2] |= 0x80;
        assert_eq!(dns_reply(&response, ip, &mut out), None);
        let full = query("a.b", TYPE_A);
        assert_eq!(dns_reply(&full[..16], ip, &mut out), None); // truncated
        assert_eq!(dns_reply(&full, ip, &mut [0u8; 20]), None); // reply too large
    }
}
