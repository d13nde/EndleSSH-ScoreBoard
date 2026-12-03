//! Endlessh-Scoreboard: wertet CLOSE-Zeilen aus und schreibt eine HTML-Seite.
//!
//! Erwartetes Logformat (Endlessh):
//! 2026-11-23T10:15:30.123Z CLOSE host=1.2.3.4 port=51234 fd=4 time=12.345 bytes=42

use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::IpAddr;
use std::path::Path;
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

/// Clientseitige Sortierung: Klick auf Spaltenkopf, erneuter Klick kehrt um.
const SORT_JS: &str = r#"
document.querySelectorAll('table.sortable').forEach(function (table) {
  var ths = table.tHead.rows[0].cells;
  var tbody = table.tBodies[0];
  Array.prototype.forEach.call(ths, function (th, col) {
    th.addEventListener('click', function () {
      var asc = !th.classList.contains('asc');
      if (!th.classList.contains('asc') && !th.classList.contains('desc')) {
        asc = th.dataset.t === 's'; // Text zuerst aufsteigend, Zahlen zuerst absteigend
      }
      Array.prototype.forEach.call(ths, function (h) { h.classList.remove('asc', 'desc'); });
      th.classList.add(asc ? 'asc' : 'desc');
      var num = th.dataset.t === 'n';
      var rows = Array.prototype.slice.call(tbody.rows);
      rows.sort(function (a, b) {
        var x = a.cells[col].dataset.v, y = b.cells[col].dataset.v, r;
        if (num) { r = parseFloat(x) - parseFloat(y); }
        else { r = x.localeCompare(y, undefined, { numeric: true }); }
        return asc ? r : -r;
      });
      rows.forEach(function (r) { tbody.appendChild(r); });
    });
  });
});
"#;

#[derive(Default, Clone)]
struct CountryStat {
    hosts: u64,
    connections: u64,
    seconds: f64,
    bytes: u64,
}

#[derive(Default)]
struct Stat {
    connections: u64,
    seconds: f64,
    bytes: u64,
    last_seen: i64,
}

struct Config {
    log: String,
    out: String,
    days: i64,
    top: usize,
    geoip: Option<String>,
}

fn parse_args() -> Config {
    let mut cfg = Config {
        log: "/var/log/endlessh.log".into(),
        out: "es_scoreboard.html".into(),
        days: 7,
        top: 10,
        geoip: None,
    };
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        let mut next = |name: &str| {
            args.next().unwrap_or_else(|| {
                eprintln!("Wert für {name} fehlt");
                exit(2)
            })
        };
        match a.as_str() {
            "-l" | "--log" => cfg.log = next("--log"),
            "-o" | "--out" => cfg.out = next("--out"),
            "-d" | "--days" => cfg.days = next("--days").parse().unwrap_or(7),
            "-t" | "--top" => cfg.top = next("--top").parse().unwrap_or(50),
            "-g" | "--geoip" => cfg.geoip = Some(next("--geoip")),
            "-h" | "--help" => {
                println!(
                    "Verwendung: endlessh_scoreboard [-l LOG] [-o HTML] [-d TAGE] [-t ANZAHL] [-g MMDB]\n\
                     Standard:   -l /var/log/endlessh/endlessh.log -o scoreboard.html -d 7 -t 50\n\
                     GeoIP:      -g sonst automatische Suche nach GeoLite2-Country/City.mmdb"
                );
                exit(0);
            }
            other => {
                eprintln!("Unbekannte Option: {other}");
                exit(2);
            }
        }
    }
    cfg
}

// --- Datumshilfen (ohne Crate), Algorithmus nach Howard Hinnant ---

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// "2026-11-23T10:15:30.123Z" -> Unix-Sekunden (UTC)
fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, se) = (n(11..13)?, n(14..16)?, n(17..19)?);
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

fn fmt_ts(t: i64) -> String {
    if t <= 0 {
        return "-".into();
    }
    let (y, m, d) = civil_from_days(t.div_euclid(86400));
    let s = t.rem_euclid(86400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", s / 3600, s % 3600 / 60, s % 60)
}

fn fmt_duration(secs: f64) -> String {
    let s = secs as u64;
    let (d, h, m, s) = (s / 86400, s % 86400 / 3600, s % 3600 / 60, s % 60);
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const GEOIP_CANDIDATES: [&str; 8] = [
    "/usr/share/GeoIP/GeoLite2-Country.mmdb",
    "/var/lib/GeoIP/GeoLite2-Country.mmdb",
    "/usr/local/share/GeoIP/GeoLite2-Country.mmdb",
    "/usr/share/GeoIP/GeoLite2-City.mmdb",
    "/var/lib/GeoIP/GeoLite2-City.mmdb",
    "/usr/local/share/GeoIP/GeoLite2-City.mmdb",
    "/usr/share/GeoIP/dbip-country-lite.mmdb",
    "/usr/share/GeoIP/dbip-city-lite.mmdb",
];

fn open_geoip(explicit: &Option<String>) -> Option<maxminddb::Reader<Vec<u8>>> {
    let path = match explicit {
        Some(p) => p.clone(),
        None => GEOIP_CANDIDATES.iter().find(|p| Path::new(p).exists())?.to_string(),
    };
    match maxminddb::Reader::open_readfile(&path) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("GeoIP-Datenbank {path} nicht lesbar: {e}");
            None
        }
    }
}

/// "Germany (DE)" bzw. "-" bei unbekannt/privat
fn lookup_country(db: &Option<maxminddb::Reader<Vec<u8>>>, host: &str) -> String {
    let Some(db) = db else { return "-".into() };
    let Ok(ip) = host.parse::<IpAddr>() else { return "-".into() };
    let Ok(rec) = db.lookup::<maxminddb::geoip2::Country>(ip) else { return "-".into() };
    let Some(c) = rec.country else { return "-".into() };
    let code = c.iso_code.unwrap_or("??");
    match c.names.as_ref().and_then(|n| n.get("en")) {
        Some(name) => format!("{name} ({code})"),
        None => code.to_string(),
    }
}

fn main() {
    let cfg = parse_args();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let cutoff = now - cfg.days * 86400;

    let file = File::open(&cfg.log).unwrap_or_else(|e| {
        eprintln!("Kann {} nicht öffnen: {e}", cfg.log);
        exit(1)
    });
    let mut reader = BufReader::with_capacity(1 << 20, file);

    let mut stats: HashMap<String, Stat> = HashMap::new();
    let (mut lines, mut used) = (0u64, 0u64);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("Lesefehler: {e}");
                exit(1);
            }
        }
        lines += 1;
        let line = String::from_utf8_lossy(&buf);
        let mut it = line.split_whitespace();
        let first = it.next().unwrap_or("");
        let Some(second) = it.next() else { continue };
        if second != "CLOSE" {
            continue;
        }

        let ts = parse_iso(first).unwrap_or(now);
        if ts < cutoff {
            continue;
        }

        let (mut host, mut time, mut bytes) = (None, 0.0f64, 0u64);
        for tok in it {
            if let Some((k, v)) = tok.split_once('=') {
                match k {
                    "host" => host = Some(v),
                    "time" => time = v.parse().unwrap_or(0.0),
                    "bytes" => bytes = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
        let Some(host) = host else { continue };
        // IPv4-mapped IPv6 (::ffff:1.2.3.4) normalisieren
        let host = host.strip_prefix("::ffff:").unwrap_or(host);

        let st = stats.entry(host.to_string()).or_default();
        st.connections += 1;
        st.seconds += time;
        st.bytes += bytes;
        st.last_seen = st.last_seen.max(ts);
        used += 1;
    }

    let geo = open_geoip(&cfg.geoip);
    if geo.is_none() && cfg.geoip.is_none() {
        eprintln!("Hinweis: keine GeoIP-Datenbank gefunden, Länderspalte bleibt leer (-g PFAD angeben).");
    }
    let countries: HashMap<&str, String> =
        stats.keys().map(|h| (h.as_str(), lookup_country(&geo, h))).collect();

    let mut rows: Vec<(&String, &Stat)> = stats.iter().collect();
    rows.sort_by(|a, b| b.1.seconds.partial_cmp(&a.1.seconds).unwrap_or(std::cmp::Ordering::Equal));

    let total_secs: f64 = stats.values().map(|s| s.seconds).sum();
    let total_conn: u64 = stats.values().map(|s| s.connections).sum();
    let total_bytes: u64 = stats.values().map(|s| s.bytes).sum();

    // Statistik nach Land (über alle Hosts, nicht nur die Top-N der Tabelle)
    let mut by_country: HashMap<&str, CountryStat> = HashMap::new();
    for (host, st) in &stats {
        let c = by_country.entry(countries[host.as_str()].as_str()).or_default();
        c.hosts += 1;
        c.connections += st.connections;
        c.seconds += st.seconds;
        c.bytes += st.bytes;
    }
    let mut country_rows: Vec<(&str, &CountryStat)> = by_country.iter().map(|(k, v)| (*k, v)).collect();
    country_rows.sort_by(|a, b| {
        b.1.seconds.partial_cmp(&a.1.seconds).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(b.0))
    });

    let out = File::create(&cfg.out).unwrap_or_else(|e| {
        eprintln!("Kann {} nicht schreiben: {e}", cfg.out);
        exit(1)
    });
    let mut w = BufWriter::new(out);

    writeln!(
        w,
        r#"<!DOCTYPE html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Endlessh Scoreboard</title>
<style>
:root {{ --bg:#fff; --fg:#1b1f23; --muted:#6a737d; --line:#e1e4e8; --head:#f6f8fa; --accent:#0b6bcb; }}
@media (prefers-color-scheme: dark) {{
  :root {{ --bg:#0f1318; --fg:#e6edf3; --muted:#8b949e; --line:#262c34; --head:#161b22; --accent:#58a6ff; }}
}}
body {{ font:15px/1.5 system-ui,sans-serif; background:var(--bg); color:var(--fg); margin:0; padding:2rem 1rem; }}
main {{ max-width:1000px; margin:0 auto; }}
h1 {{ margin:0 0 .25rem; }}
h2 {{ margin:2rem 0 .5rem; font-size:1.15rem; }}
.bar {{ position:relative; min-width:140px; height:1.4rem; background:var(--head); border-radius:4px; overflow:hidden; }}
.bar span {{ position:absolute; top:0; bottom:0; left:0; background:var(--accent); opacity:.4; }}
.bar b {{ position:relative; display:block; padding:0 .5rem; font-weight:500; font-size:.85em; line-height:1.4rem; text-align:right; }}
.sub {{ color:var(--muted); margin-bottom:1.5rem; }}
.cards {{ display:flex; gap:1rem; flex-wrap:wrap; margin-bottom:1.5rem; }}
.card {{ flex:1 1 180px; border:1px solid var(--line); border-radius:8px; padding:.75rem 1rem; }}
.card b {{ display:block; font-size:1.4rem; color:var(--accent); }}
.wrap {{ overflow-x:auto; }}
table {{ border-collapse:collapse; width:100%; }}
th,td {{ padding:.45rem .7rem; border-bottom:1px solid var(--line); text-align:left; white-space:nowrap; }}
th {{ background:var(--head); position:sticky; top:0; cursor:pointer; user-select:none; }}
th:hover {{ color:var(--accent); }}
th.asc::after {{ content:" \25B2"; font-size:.7em; }}
th.desc::after {{ content:" \25BC"; font-size:.7em; }}
td.n, th.n {{ text-align:right; font-variant-numeric:tabular-nums; }}
code {{ font-family:ui-monospace,monospace; }}
</style>
</head>
<body>
<main>
<h1>Endlessh Scoreboard</h1>
<div class="sub">Letzte {days} Tage · erzeugt {now} · {used} von {lines} Logzeilen ausgewertet</div>
<div class="cards">
<div class="card">Angreifer<b>{hosts}</b></div>
<div class="card">Verbindungen<b>{conn}</b></div>
<div class="card">Aufgehaltene Zeit<b>{dur}</b></div>
<div class="card">Gesendete Daten<b>{bytes}</b></div>
</div>
<h2>Hosts</h2>
<div class="wrap">
<table class="sortable">
<thead><tr><th class="n" data-t="n">#</th><th data-t="s">Host</th><th data-t="s">Land</th><th class="n" data-t="n">Verbindungen</th><th class="n desc" data-t="n">Zeit aufgehalten</th><th class="n" data-t="n">Daten</th><th data-t="n">Zuletzt gesehen</th></tr></thead>
<tbody>"#,
        days = cfg.days,
        now = fmt_ts(now),
        used = used,
        lines = lines,
        hosts = stats.len(),
        conn = total_conn,
        dur = fmt_duration(total_secs),
        bytes = fmt_bytes(total_bytes),
    )
    .unwrap();

    for (i, (host, st)) in rows.iter().take(cfg.top).enumerate() {
        writeln!(
            w,
            "<tr><td class=\"n\" data-v=\"{}\">{}</td><td data-v=\"{}\"><code>{}</code></td><td data-v=\"{}\">{}</td><td class=\"n\" data-v=\"{}\">{}</td><td class=\"n\" data-v=\"{}\">{}</td><td class=\"n\" data-v=\"{}\">{}</td><td data-v=\"{}\">{}</td></tr>",
            i + 1,
            i + 1,
            esc(host),
            esc(host),
            esc(&countries[host.as_str()]),
            esc(&countries[host.as_str()]),
            st.connections,
            st.connections,
            st.seconds,
            fmt_duration(st.seconds),
            st.bytes,
            fmt_bytes(st.bytes),
            st.last_seen,
            fmt_ts(st.last_seen),
        )
        .unwrap();
    }

    writeln!(w, "</tbody>\n</table>\n</div>").unwrap();

    writeln!(
        w,
        "<h2>Länder (Anteil ab 5 %)</h2>\n<div class=\"wrap\">\n<table class=\"sortable\">\n<thead><tr><th data-t=\"s\">Land</th><th class=\"n\" data-t=\"n\">Hosts</th><th class=\"n\" data-t=\"n\">Verbindungen</th><th class=\"n desc\" data-t=\"n\">Zeit aufgehalten</th><th class=\"n\" data-t=\"n\">Anteil Zeit</th><th class=\"n\" data-t=\"n\">Daten</th></tr></thead>\n<tbody>"
    )
    .unwrap();
    // Länder ab 5 % Anteil (inklusive) einzeln, der Rest wird zu "Übrige Länder" zusammengefasst
    let mut shown: Vec<(String, CountryStat)> = Vec::new();
    let mut rest = CountryStat::default();
    let mut rest_any = false;
    for (name, c) in &country_rows {
        if total_secs <= 0.0 || c.seconds * 100.0 < total_secs * 5.0 {
            rest.hosts += c.hosts;
            rest.connections += c.connections;
            rest.seconds += c.seconds;
            rest.bytes += c.bytes;
            rest_any = true;
        } else {
            let label = if *name == "-" { "Unbekannt / privat" } else { name };
            shown.push((label.to_string(), CountryStat::clone(c)));
        }
    }
    if rest_any {
        shown.push(("Übrige Länder".to_string(), rest));
    }
    for (label, c) in &shown {
        let share = if total_secs > 0.0 { c.seconds / total_secs * 100.0 } else { 0.0 };
        writeln!(
            w,
            "<tr><td data-v=\"{l}\">{l}</td><td class=\"n\" data-v=\"{h}\">{h}</td><td class=\"n\" data-v=\"{cn}\">{cn}</td><td class=\"n\" data-v=\"{sec}\">{dur}</td><td data-v=\"{share}\"><div class=\"bar\"><span style=\"width:{share:.1}%\"></span><b>{share:.1} %</b></div></td><td class=\"n\" data-v=\"{by}\">{byt}</td></tr>",
            l = esc(label),
            h = c.hosts,
            cn = c.connections,
            sec = c.seconds,
            dur = fmt_duration(c.seconds),
            share = share,
            by = c.bytes,
            byt = fmt_bytes(c.bytes),
        )
        .unwrap();
    }
    writeln!(w, "</tbody>\n</table>\n</div>\n</main>\n<script>{}</script>\n</body>\n</html>", SORT_JS)
        .unwrap();
    w.flush().unwrap();

    println!("{} Hosts, {} Zeilen ausgewertet -> {}", stats.len(), used, cfg.out);
}
