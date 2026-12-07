//! HLS (`.m3u8`) recording: follow a master playlist to a variant, then poll the
//! media playlist and concatenate each new segment into one output file until the
//! time limit or `#EXT-X-ENDLIST`. AES-128 encrypted segments are decrypted, and
//! fMP4 playlists get their initialization section (`#EXT-X-MAP`) at the start
//! of every output part.
//!
//! Everything here comes from the server, so downloads are size/time bounded,
//! the poll interval is clamped, and transient fetch failures are retried
//! rather than ending a scheduled recording.

use crate::cli::{Config, HlsVariant};
use crate::conn;
use crate::http::{self, Limits};
use crate::recorder::{file_name, name_first_part, part_path, refuse_symlink};
use crate::url;
use crate::util::{fmt_dur, now_stamp, printable, sanitize, RetryLog};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PLAYLIST: Limits = Limits {
    max_bytes: 2 * 1024 * 1024,
    max_time: Duration::from_secs(30),
};
const KEY: Limits = Limits {
    max_bytes: 1024,
    max_time: Duration::from_secs(30),
};
const SEGMENT: Limits = Limits {
    max_bytes: 16 * 1024 * 1024,
    max_time: Duration::from_secs(120),
};
/// fMP4 initialization section (`#EXT-X-MAP`): codec setup, a few KB.
const INIT: Limits = Limits {
    max_bytes: 1024 * 1024,
    max_time: Duration::from_secs(30),
};
/// Longest wait between playlist polls, whatever TARGETDURATION says.
const MAX_POLL: u64 = 30;

/// An initialization section: where it came from, and its bytes.
type Init = (String, Vec<u8>);

pub fn rip(url: &str, cfg: &Config, deadline: Option<Instant>) -> Result<(), String> {
    let say = |m: &str| {
        if !cfg.quiet {
            crate::elog!("{m}");
        }
    };
    let start = Instant::now();

    // Fetch the playlist; follow a master playlist to the chosen variant.
    // Relative URIs resolve against the URL actually served (post-redirect).
    let first = http::fetch(url, cfg, PLAYLIST)?;
    let text = String::from_utf8_lossy(&first.body).to_string();
    if !text.contains("#EXTM3U") {
        return Err("not an HLS playlist (missing #EXTM3U)".to_string());
    }
    let media_url = if text.contains("#EXT-X-STREAM-INF") {
        let v = pick_variant(&text, &cfg.hls_variant).ok_or("no variant in master playlist")?;
        let resolved = url::join(&first.url, &v);
        say(&format!("HLS master -> variant: {}", printable(&resolved)));
        resolved
    } else {
        first.url.clone()
    };

    // Output: a single file (overwritten, but never through a symlink).
    let outdir = PathBuf::from(cfg.output_dir.clone().unwrap_or_else(|| ".".to_string()));
    std::fs::create_dir_all(&outdir).map_err(|e| e.to_string())?;
    let name = match &cfg.single_file_name {
        Some(n) => n.clone(),
        None => format!("hls_{}.ts", now_stamp()),
    };
    let name = sanitize(&name);
    let path = outdir.join(if name.is_empty() {
        "hls.ts".to_string()
    } else {
        name
    });
    say(&format!(
        "[hls file] {}",
        printable(&path.display().to_string())
    ));
    let mut out = Output::create(path)?;

    let max_bytes = cfg.max_megabytes.map(|m| m.saturating_mul(1024 * 1024));
    let expired = |total: u64| {
        deadline.is_some_and(|d| Instant::now() >= d)
            || conn::stop_requested()
            || max_bytes.is_some_and(|mb| total >= mb)
    };
    // Sleep `secs`, but never past the deadline.
    let nap = |secs: u64| {
        let mut d = Duration::from_secs(secs.clamp(1, MAX_POLL));
        if let Some(dl) = deadline {
            d = d.min(dl.saturating_duration_since(Instant::now()));
        }
        conn::sleep(d);
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut key_cache: HashMap<String, [u8; 16]> = HashMap::new();
    let mut total: u64 = 0;
    let mut nsegs: u64 = 0;
    let mut skipped: u64 = 0;
    let mut last_seq: Option<u64> = None; // media sequence of the last segment written
    let mut down: Option<RetryLog> = None; // the playlist is failing

    loop {
        if expired(total) {
            break;
        }
        let (mptext, base) = match http::fetch(&media_url, cfg, PLAYLIST) {
            Ok(mp) => (String::from_utf8_lossy(&mp.body).to_string(), mp.url),
            Err(e) => {
                if expired(total) {
                    break;
                }
                // A blip on the playlist must not end a scheduled recording.
                down.get_or_insert_with(|| RetryLog::new("HLS playlist fetch failed"))
                    .fail(&e);
                nap(2);
                continue;
            }
        };
        if let Some(d) = down.take() {
            crate::elog!("  ! HLS playlist back after {}", fmt_dur(d.down_for()));
        }
        let target = parse_target_duration(&mptext).unwrap_or(3);
        let entries = parse_media(&mptext)?; // unsupported METHOD: cannot record at all
        let current: HashSet<String> = entries.iter().map(|e| url::join(&base, &e.url)).collect();
        let current_keys: HashSet<String> = entries
            .iter()
            .flat_map(|e| [e.key.as_ref(), e.map.as_ref().and_then(|m| m.key.as_ref())])
            .flatten()
            .map(|k| url::join(&base, &k.uri))
            .collect();

        let mut got_new = false;
        for entry in entries {
            if expired(total) {
                break;
            }
            let segurl = url::join(&base, &entry.url);
            if !seen.insert(segurl.clone()) {
                continue;
            }
            // fMP4: a new initialization section is fetched when it changes.
            let want_init = entry.map.as_ref().map(|m| url::join(&base, &m.uri));
            let init_changed = want_init.as_deref() != out.init_url();
            // Any per-segment problem (fetch, key, decryption) loses that
            // segment only, never the recording.
            let fetched = fetch_media(
                &segurl,
                entry.key.as_ref(),
                entry.seq,
                &base,
                cfg,
                &mut key_cache,
                SEGMENT,
            )
            .and_then(|seg| {
                let init = match (&entry.map, want_init) {
                    (Some(m), Some(u)) if init_changed => {
                        let key = m.key.as_ref();
                        let bytes =
                            fetch_media(&u, key, entry.seq, &base, cfg, &mut key_cache, INIT)
                                .map_err(|e| format!("initialization section: {e}"))?;
                        Some((u, bytes))
                    }
                    _ => None,
                };
                Ok((seg, init))
            });
            let (seg, init) = match fetched {
                Ok(f) => f,
                Err(e) => {
                    if expired(total) {
                        break;
                    }
                    say(&format!("  ! HLS segment skipped ({})", printable(&e)));
                    skipped += 1;
                    continue;
                }
            };
            if init_changed {
                out.init = init;
            }
            // Segments missing before this one (skipped, or gone from the
            // playlist before we got them — a long outage) or a restarted
            // sequence: the audio has a hole, so continue in the next part.
            if let Some(last) = last_seq.filter(|&l| entry.seq != l.wrapping_add(1)) {
                let why = if entry.seq > last {
                    format!("{} HLS segment(s) missing", entry.seq - last - 1)
                } else {
                    "HLS media sequence restarted".to_string()
                };
                if !out.split(&why)? && init_changed {
                    out.write_init()?;
                }
            } else if init_changed {
                out.restart_with_init()?;
            }
            last_seq = Some(entry.seq);
            out.write(&seg)?;
            total += seg.len() as u64;
            nsegs += 1;
            got_new = true;
        }
        // Only remember segments/keys still in the playlist window (bounded
        // memory for 24/7 recordings).
        seen.retain(|u| current.contains(u));
        key_cache.retain(|u, _| current_keys.contains(u));

        if mptext.contains("#EXT-X-ENDLIST") {
            say("HLS: #EXT-X-ENDLIST (VOD end)");
            break;
        }
        if expired(total) {
            break;
        }
        nap(if got_new { 1 } else { target });
    }
    if skipped > 0 {
        say(&format!(
            "  ! {skipped} HLS segment(s) could not be recorded"
        ));
    }

    out.file.flush().map_err(|e| e.to_string())?;
    say(&format!(
        "done ({:.0}s, {nsegs} segments, {} KB).",
        start.elapsed().as_secs_f64(),
        total / 1024
    ));
    Ok(())
}

/// The output file. A hole in the audio splits it like a dropped Icecast
/// stream: `X.aac` becomes `X_c1.aac` and recording goes on in `X_c2.aac`
/// (then `_c3`...). Never written through a symlink. With fMP4 segments every
/// part starts with the initialization section, so each one plays on its own.
struct Output {
    base: PathBuf,
    path: PathBuf,
    file: File,
    part: u32,  // 0 until the first split
    media: u64, // segment bytes in the current part
    init: Option<Init>,
}

fn io_err(e: std::io::Error) -> String {
    e.to_string()
}

impl Output {
    fn create(path: PathBuf) -> Result<Self, String> {
        let file = Self::open(&path)?;
        Ok(Output {
            base: path.clone(),
            path,
            file,
            part: 0,
            media: 0,
            init: None,
        })
    }

    fn open(path: &Path) -> Result<File, String> {
        refuse_symlink(path).map_err(io_err)?;
        File::create(path).map_err(io_err)
    }

    fn init_url(&self) -> Option<&str> {
        self.init.as_ref().map(|(u, _)| u.as_str())
    }

    fn write(&mut self, seg: &[u8]) -> Result<(), String> {
        self.file.write_all(seg).map_err(io_err)?;
        self.media += seg.len() as u64;
        Ok(())
    }

    fn write_init(&mut self) -> Result<(), String> {
        match &self.init {
            Some((_, bytes)) => self.file.write_all(bytes).map_err(io_err),
            None => Ok(()),
        }
    }

    /// The initialization section changed: a part holding no segments yet
    /// starts over with it; otherwise the new one starts a new part.
    fn restart_with_init(&mut self) -> Result<(), String> {
        if self.media == 0 {
            self.file.set_len(0).map_err(io_err)?;
            self.file.seek(SeekFrom::Start(0)).map_err(io_err)?;
            return self.write_init();
        }
        if !self.split("HLS initialization section changed")? {
            self.write_init()?; // no new part: keep what follows decodable
        }
        Ok(())
    }

    /// Continue in the next part; returns false if it could not be created
    /// (recording then goes on in the current one). Only a failing write is
    /// an error: trouble with the part files never ends the recording.
    fn split(&mut self, why: &str) -> Result<bool, String> {
        self.file.flush().map_err(io_err)?;
        let part = if self.part == 0 { 2 } else { self.part + 1 };
        let next = part_path(&self.base, part);
        let file = match Self::open(&next) {
            Ok(f) => f,
            Err(e) => {
                crate::elog!(
                    "  ! {why}, but cannot create {} ({e}); continuing in {}",
                    file_name(&next),
                    file_name(&self.path)
                );
                return Ok(false);
            }
        };
        // Close the current part before renaming it: Windows cannot rename
        // an open file.
        drop(std::mem::replace(&mut self.file, file));
        let cur = std::mem::replace(&mut self.path, next);
        let done = if self.part == 0 {
            name_first_part(cur, &self.base)
        } else {
            cur
        };
        self.part = part;
        self.media = 0;
        crate::elog!(
            "  ! {why}: {} -> continuing in {}",
            file_name(&done),
            file_name(&self.path)
        );
        self.write_init()?;
        Ok(true)
    }
}

/// Fetch a segment or initialization section, decrypting it if a key
/// applies (keys are cached by URL in `keys`).
fn fetch_media(
    url: &str,
    key: Option<&KeyInfo>,
    seq: u64,
    playlist: &str,
    cfg: &Config,
    keys: &mut HashMap<String, [u8; 16]>,
    limits: Limits,
) -> Result<Vec<u8>, String> {
    let data = fetch_retry(url, cfg, limits)?;
    let Some(k) = key else {
        return Ok(data);
    };
    let key_url = url::join(playlist, &k.uri);
    let key = match keys.get(&key_url) {
        Some(key) => *key,
        None => {
            let key = fetch_key(&key_url, playlist, cfg)?;
            keys.insert(key_url, key);
            key
        }
    };
    let iv = k.iv.unwrap_or_else(|| iv_from_seq(seq));
    aes128_cbc_decrypt(&key, &iv, &data).ok_or_else(|| "AES-128 decryption failed".to_string())
}

/// Fetch a 16-byte AES key. With certificate checks on, a key referenced from
/// an https playlist must itself come over https (not in cleartext).
fn fetch_key(key_url: &str, playlist: &str, cfg: &Config) -> Result<[u8; 16], String> {
    if cfg.ssl_verify
        && playlist.to_ascii_lowercase().starts_with("https://")
        && !key_url.to_ascii_lowercase().starts_with("https://")
    {
        return Err("refusing to fetch an HLS key over plain http".to_string());
    }
    let kb = fetch_retry(key_url, cfg, KEY)?;
    kb.as_slice()
        .try_into()
        .map_err(|_| format!("HLS key is {} bytes, expected 16", kb.len()))
}

#[derive(Clone)]
struct KeyInfo {
    uri: String,
    iv: Option<[u8; 16]>,
}

/// `#EXT-X-MAP`: the initialization section fMP4 segments need.
#[derive(Clone)]
struct MapInfo {
    uri: String,
    key: Option<KeyInfo>, // the key in force where it was declared
}

struct SegEntry {
    url: String,
    seq: u64,
    key: Option<KeyInfo>,
    map: Option<MapInfo>,
}

/// Parse a media playlist into segments, tracking media sequence, the active
/// `#EXT-X-KEY` and `#EXT-X-MAP`. Errors on what we can't handle (SAMPLE-AES
/// encryption, an initialization section given as a byte range).
fn parse_media(mp: &str) -> Result<Vec<SegEntry>, String> {
    let mut seq = mp
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("#EXT-X-MEDIA-SEQUENCE:")
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    let mut key: Option<KeyInfo> = None;
    let mut map: Option<MapInfo> = None;
    let mut out = Vec::new();

    for line in mp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attrs(rest);
            match attrs.get("METHOD").map(|s| s.as_str()) {
                Some("NONE") | None => key = None,
                Some("AES-128") => {
                    let uri = attrs.get("URI").cloned().unwrap_or_default();
                    let iv = attrs.get("IV").and_then(|v| parse_hex_iv(v));
                    key = Some(KeyInfo { uri, iv });
                }
                Some(other) => {
                    return Err(format!("HLS encryption METHOD={other} is not supported"));
                }
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attrs(rest);
            if attrs.contains_key("BYTERANGE") {
                return Err("HLS #EXT-X-MAP with BYTERANGE is not supported".to_string());
            }
            map = attrs.get("URI").map(|uri| MapInfo {
                uri: uri.clone(),
                key: key.clone(),
            });
        } else if !line.is_empty() && !line.starts_with('#') {
            out.push(SegEntry {
                url: line.to_string(),
                seq,
                key: key.clone(),
                map: map.clone(),
            });
            seq = seq.wrapping_add(1);
        }
    }
    Ok(out)
}

/// Parse `KEY=VALUE,KEY="QUOTED",...` attribute lists.
fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // key
        let kstart = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key = s[kstart..i].trim().to_string();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let vstart = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let v = s[vstart..i].to_string();
            i += 1; // skip closing quote
            v
        } else {
            let vstart = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            s[vstart..i].trim().to_string()
        };
        map.insert(key.to_ascii_uppercase(), val);
        while i < bytes.len() && (bytes[i] == b',' || bytes[i] == b' ') {
            i += 1;
        }
    }
    map
}

/// Fetch with one retry after a short pause (segments/keys are small and a
/// single transient failure is common on CDNs).
fn fetch_retry(url: &str, cfg: &Config, limits: Limits) -> Result<Vec<u8>, String> {
    match http::fetch(url, cfg, limits) {
        Ok(f) => Ok(f.body),
        Err(_) => {
            conn::sleep(Duration::from_secs(1));
            http::fetch(url, cfg, limits).map(|f| f.body)
        }
    }
}

fn parse_hex_iv(v: &str) -> Option<[u8; 16]> {
    let h = v.trim().trim_start_matches("0x").trim_start_matches("0X");
    // ASCII hex only: byte-slicing below must never split a UTF-8 character.
    if h.len() != 32 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// Default HLS IV: the 128-bit big-endian media sequence number.
fn iv_from_seq(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

fn aes128_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Option<Vec<u8>> {
    use cbc::cipher::block_padding::Pkcs7;
    use cbc::cipher::{BlockDecryptMut, KeyIvInit};
    type Dec = cbc::Decryptor<aes::Aes128>;
    Dec::new(key.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .ok()
}

fn parse_target_duration(mp: &str) -> Option<u64> {
    mp.lines().find_map(|l| {
        l.trim()
            .strip_prefix("#EXT-X-TARGETDURATION:")
            .and_then(|v| v.trim().parse().ok())
    })
}

/// Find `key` (e.g. "BANDWIDTH=") anywhere in a line and parse the number after it.
fn extract_attr_u64(line: &str, key: &str) -> Option<u64> {
    let idx = line.find(key)? + key.len();
    let digits: String = line[idx..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn pick_variant(master: &str, want: &HlsVariant) -> Option<String> {
    let lines: Vec<&str> = master.lines().collect();
    let mut variants: Vec<(u64, String)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim().starts_with("#EXT-X-STREAM-INF") {
            let bw = extract_attr_u64(lines[i], "BANDWIDTH=").unwrap_or(0);
            let mut j = i + 1;
            while j < lines.len()
                && (lines[j].trim().is_empty() || lines[j].trim().starts_with('#'))
            {
                j += 1;
            }
            if j < lines.len() {
                variants.push((bw, lines[j].trim().to_string()));
                i = j;
            }
        }
        i += 1;
    }
    if variants.is_empty() {
        return None;
    }
    variants.sort_by_key(|(bw, _)| *bw);
    let chosen = match want {
        HlsVariant::Best => variants.last(),
        HlsVariant::Worst => variants.first(),
        HlsVariant::Bitrate(target) => {
            let t = *target as u64;
            variants
                .iter()
                .rev()
                .find(|(bw, _)| *bw <= t)
                .or_else(|| variants.first())
        }
    };
    chosen.map(|(_, uri)| uri.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_applies_to_following_segments() {
        let mp = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                  #EXTINF:2,\na.m4s\n#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:2,\nb.m4s\n";
        let e = parse_media(mp).unwrap();
        let maps: Vec<_> = e
            .iter()
            .map(|s| s.map.as_ref().unwrap().uri.as_str())
            .collect();
        assert_eq!(maps, ["init.mp4", "init2.mp4"]);
        assert_eq!((e[0].seq, e[1].seq), (5, 6));
        assert!(parse_media("#EXTINF:2,\nplain.ts\n").unwrap()[0]
            .map
            .is_none());
        assert!(parse_media("#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"9@0\"\nx.m4s\n").is_err());
    }

    #[test]
    fn every_part_starts_with_the_init_section() {
        let dir = std::env::temp_dir().join(format!("crab_hls_init_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut out = Output::create(dir.join("x.mp4")).unwrap();
        let init = |u: &str, b: &[u8]| Some((u.to_string(), b.to_vec()));
        out.init = init("i0", b"OLD");
        out.restart_with_init().unwrap();
        out.init = init("i1", b"INIT1"); // changed before any segment: replaces it
        out.restart_with_init().unwrap();
        out.write(b"seg1").unwrap();
        assert!(out.split("gap").unwrap());
        out.write(b"seg2").unwrap();
        out.init = init("i2", b"INIT2"); // changed mid-part: a new part
        out.restart_with_init().unwrap();
        out.write(b"seg3").unwrap();
        out.file.flush().unwrap();
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        assert_eq!(read("x_c1.mp4"), b"INIT1seg1");
        assert_eq!(read("x_c2.mp4"), b"INIT1seg2");
        assert_eq!(read("x_c3.mp4"), b"INIT2seg3");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hex_iv_rejects_non_ascii() {
        // 32 bytes, but multi-byte chars: must not panic on char boundaries
        assert_eq!(parse_hex_iv("0xaa€€€€€€€€€€"), None);
        let iv = parse_hex_iv("0x000102030405060708090A0B0C0D0E0F").unwrap();
        assert_eq!(iv[15], 0x0f);
    }

    #[test]
    fn variant_pick() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlo.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=256000\nhi.m3u8\n";
        assert_eq!(
            pick_variant(m, &HlsVariant::Best).as_deref(),
            Some("hi.m3u8")
        );
        assert_eq!(
            pick_variant(m, &HlsVariant::Worst).as_deref(),
            Some("lo.m3u8")
        );
        assert_eq!(
            pick_variant(m, &HlsVariant::Bitrate(100000)).as_deref(),
            Some("lo.m3u8")
        );
    }
}
