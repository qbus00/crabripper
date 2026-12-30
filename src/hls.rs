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
use crate::http::{self, FetchError, Limits};
use crate::recorder::{file_name, name_first_part, part_path, refuse_symlink};
use crate::url;
use crate::util::{fmt_dur, now_stamp, printable, sanitize, RetryLog};
use std::collections::{HashMap, HashSet, VecDeque};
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
/// While the playlist keeps failing, its address is looked up again after every
/// this many failures.
const RENEW_EVERY: u32 = 3;
/// How many segment addresses to remember: more than a live playlist lists.
const SEEN_MAX: usize = 512;
/// Playlists that look old but keep moving on for this many target durations
/// come from a stream that started counting again.
const RESTART_WAIT: u64 = 5;

/// An initialization section: where it came from, and its bytes.
type Init = (String, Vec<u8>);

pub fn rip(url: &str, cfg: &Config, deadline: Option<Instant>) -> Result<(), String> {
    let say = |m: &str| {
        if !cfg.quiet {
            crate::elog!("{m}");
        }
    };
    let start = Instant::now();

    let (mut media_url, from_master) = find_media(url, cfg).map_err(|e| e.why)?;
    if from_master {
        say(&format!("HLS master -> variant: {}", printable(&media_url)));
    }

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

    let mut progress = Progress::default();
    let mut key_cache: HashMap<String, [u8; 16]> = HashMap::new();
    let mut total: u64 = 0;
    let mut nsegs: u64 = 0;
    let mut skipped: u64 = 0;
    let mut last_seq: Option<u64> = None; // media sequence of the last segment written
    let mut hole: Option<&str> = None; // audio lost before the next segment, if unnumbered
    let mut down: Option<RetryLog> = None; // the playlist is failing
    let mut failures = 0; // ... this many times in a row

    loop {
        if expired(total) {
            break;
        }
        let (mptext, base) = match fetch_media_playlist(&media_url, cfg) {
            Ok(mp) => mp,
            Err(e) => {
                if expired(total) {
                    break;
                }
                failures += 1;
                // Some servers give each listener an address that stops
                // working after a while: get a new one the way we got this.
                let refused = e.status.is_some_and(|c| (400..500).contains(&c));
                if (failures == 1 && refused) || failures % RENEW_EVERY == 0 {
                    if let Ok((new, _)) = find_media(url, cfg) {
                        if new != media_url {
                            if cfg.debug {
                                crate::elog!("[debug] new HLS playlist: {}", printable(&new));
                            }
                            media_url = new;
                            continue;
                        }
                    }
                }
                // A blip on the playlist must not end a scheduled recording.
                down.get_or_insert_with(|| RetryLog::new("HLS playlist fetch failed"))
                    .fail(&e.why);
                nap(2);
                continue;
            }
        };
        failures = 0;
        if let Some(d) = down.take() {
            crate::elog!("  ! HLS playlist back after {}", fmt_dur(d.down_for()));
        }
        let target = parse_target_duration(&mptext).unwrap_or(3);
        let mut list = parse_media(&mptext)?; // unsupported METHOD: cannot record at all
        for e in &mut list.entries {
            e.url = url::join(&base, &e.url);
        }
        let (entries, numbered) = (&list.entries, list.numbered);
        let current_keys: HashSet<String> = entries
            .iter()
            .flat_map(|e| [e.key.as_ref(), e.map.as_ref().and_then(|m| m.key.as_ref())])
            .flatten()
            .map(|k| url::join(&base, &k.uri))
            .collect();

        let news = progress.news(&list, target, Instant::now());
        if news.hole {
            hole = Some("HLS segment(s) missing");
        }
        let mut got_new = false;
        for entry in &entries[news.from..] {
            if expired(total) {
                break;
            }
            // Byte ranges are not supported: the file they are parts of is
            // recorded whole, once.
            let covered = entry.range && progress.seen.contains(&entry.url);
            progress.done(entry, numbered);
            if covered {
                last_seq = last_seq.map(|l| l.max(entry.seq));
                continue;
            }
            // fMP4: a new initialization section is fetched when it changes.
            let want_init = entry.map.as_ref().map(|m| url::join(&base, &m.uri));
            let init_changed = want_init.as_deref() != out.init_url();
            // Any per-segment problem (fetch, key, decryption) loses that
            // segment only, never the recording.
            let fetched = fetch_media(
                &entry.url,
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
                    hole = Some("HLS segment(s) missing");
                    continue;
                }
            };
            if init_changed {
                out.init = init;
            }
            // Segments missing before this one (skipped, or gone from the
            // playlist before we got them — a long outage) or a restarted
            // sequence: the audio has a hole, so continue in the next part.
            let why = match last_seq {
                None => None,
                Some(_) if !numbered => hole.map(str::to_string),
                Some(last) if entry.seq == last.wrapping_add(1) => None,
                Some(last) if entry.seq > last => {
                    Some(format!("{} HLS segment(s) missing", entry.seq - last - 1))
                }
                Some(_) => Some("HLS media sequence restarted".to_string()),
            };
            if let Some(why) = why {
                if !out.split(&why)? && init_changed {
                    out.write_init()?;
                }
            } else if init_changed {
                out.restart_with_init()?;
            }
            hole = None;
            last_seq = Some(entry.seq);
            out.write(&seg)?;
            total += seg.len() as u64;
            nsegs += 1;
            got_new = true;
        }
        // Only remember keys still in the playlist window (bounded memory for
        // 24/7 recordings).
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

/// Fetch a playlist: its text, and the URL actually served (post-redirect),
/// which relative URIs resolve against. Anything else the server answers with,
/// such as an error page sent as 200, is a failure like any other.
fn fetch_playlist(url: &str, cfg: &Config) -> Result<(String, String), FetchError> {
    let got = http::fetch(url, cfg, PLAYLIST)?;
    let text = String::from_utf8_lossy(&got.body).to_string();
    if !is_playlist(&text) {
        return Err("not an HLS playlist (missing #EXTM3U)".to_string().into());
    }
    Ok((text, got.url))
}

/// The same, for an address that must not lead to a master playlist.
fn fetch_media_playlist(url: &str, cfg: &Config) -> Result<(String, String), FetchError> {
    let got = fetch_playlist(url, cfg)?;
    if is_master(&got.0) {
        return Err("got a master playlist instead of a media one"
            .to_string()
            .into());
    }
    Ok(got)
}

fn is_playlist(text: &str) -> bool {
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
}

fn is_master(text: &str) -> bool {
    text.contains("#EXT-X-STREAM-INF")
}

/// Find the media playlist from the address the user gave: the chosen variant
/// of a master playlist (then the flag is true), or the playlist itself.
fn find_media(url: &str, cfg: &Config) -> Result<(String, bool), FetchError> {
    let (text, base) = fetch_playlist(url, cfg)?;
    if !is_master(&text) {
        return Ok((base, false));
    }
    let v = pick_variant(&text, &cfg.hls_variant)
        .ok_or_else(|| "no variant in master playlist".to_string())?;
    Ok((url::join(&base, &v), true))
}

/// Which segments have been dealt with, written or given up on, to tell what is
/// new in each playlist. Segments go by their number: addresses may change from
/// one playlist to the next (tokens) or be used again.
#[derive(Default)]
struct Progress {
    last: Option<u64>,      // the number of the latest one
    seen: VecDeque<String>, // the addresses of the latest ones, in order
    // Since when there have been only old playlists, and the newest segment of
    // the first of them.
    old: Option<(Instant, String)>,
}

/// The part of a playlist that is new.
#[derive(Debug, PartialEq)]
struct News {
    from: usize, // index of the first new segment
    hole: bool,  // it does not follow the latest one
}

impl Progress {
    fn done(&mut self, e: &SegEntry, numbered: bool) {
        if numbered {
            self.last = Some(e.seq);
        }
        if self.seen.len() >= SEEN_MAX {
            self.seen.pop_front();
        }
        self.seen.push_back(e.url.clone());
    }

    /// What is new in `list`, whose addresses are absolute. A server may answer
    /// with a copy that is a little old (nothing is new), or start counting
    /// again (everything is).
    fn news(&mut self, list: &Playlist, target: u64, now: Instant) -> News {
        let n = list.entries.len();
        let from = |from| News { from, hole: false };
        let (Some(newest), Some(latest)) = (list.entries.last(), self.seen.back()) else {
            return from(0); // an empty playlist, or the first one
        };
        let next = match self.last.filter(|_| list.numbered) {
            Some(last) if newest.seq > last => list.entries.iter().position(|e| e.seq > last),
            // Behind by no more than the playlist's length: it will catch up.
            // (Not if it was further behind before: a new count, going up.)
            Some(last) if last - newest.seq <= n as u64 && self.old.is_none() => Some(n),
            Some(_) => None,
            // No numbers to go by: what follows the latest segment.
            None => (list.entries.iter().rposition(|e| e.url == *latest)).map(|i| i + 1),
        };
        if let Some(i) = next {
            if i < n {
                self.old = None;
            }
            return from(i);
        }
        // A very old copy, a new count, or (without numbers) a long outage.
        // Addresses never seen before settle it. A new count can use the same
        // ones again, though: then see whether the playlist moves on and yet
        // never gets to anything new. (One that stands still has nothing new.)
        if list.entries.iter().any(|e| self.seen.contains(&e.url)) {
            let mark = match list.numbered {
                true => newest.seq.to_string(),
                false => newest.url.clone(),
            };
            let wait = Duration::from_secs(RESTART_WAIT * target.clamp(1, MAX_POLL));
            let (since, first) = self.old.get_or_insert_with(|| (now, mark.clone()));
            if *first == mark || now.duration_since(*since) < wait {
                return from(n);
            }
        }
        self.old = None;
        News {
            from: 0,
            hole: true,
        }
    }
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
    range: bool, // only a part of the file at `url` (#EXT-X-BYTERANGE)
    key: Option<KeyInfo>,
    map: Option<MapInfo>,
}

struct Playlist {
    entries: Vec<SegEntry>,
    /// It says what number its first segment has; without that, the numbers
    /// count from 0 in every playlist and don't tell segments apart.
    numbered: bool,
}

/// Parse a media playlist into segments, tracking media sequence, the active
/// `#EXT-X-KEY` and `#EXT-X-MAP`. Errors on what we can't handle (SAMPLE-AES
/// encryption, an initialization section given as a byte range).
fn parse_media(mp: &str) -> Result<Playlist, String> {
    let first = mp.lines().find_map(|l| {
        l.trim()
            .strip_prefix("#EXT-X-MEDIA-SEQUENCE:")
            .and_then(|v| v.trim().parse::<u64>().ok())
    });
    let mut seq = first.unwrap_or(0);
    let mut range = false;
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
        } else if line.starts_with("#EXT-X-BYTERANGE:") {
            range = true;
        } else if !line.is_empty() && !line.starts_with('#') {
            out.push(SegEntry {
                url: line.to_string(),
                seq,
                range: std::mem::take(&mut range),
                key: key.clone(),
                map: map.clone(),
            });
            seq = seq.wrapping_add(1);
        }
    }
    Ok(Playlist {
        entries: out,
        numbered: first.is_some(),
    })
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
            let again = http::fetch(url, cfg, limits);
            again.map(|f| f.body).map_err(|e| e.why)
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
        let e = parse_media(mp).unwrap().entries;
        let maps: Vec<_> = e
            .iter()
            .map(|s| s.map.as_ref().unwrap().uri.as_str())
            .collect();
        assert_eq!(maps, ["init.mp4", "init2.mp4"]);
        assert_eq!((e[0].seq, e[1].seq), (5, 6));
        assert!(parse_media("#EXTINF:2,\nplain.ts\n").unwrap().entries[0]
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

    /// A playlist of the segments in `seqs`, with addresses made by `url`.
    fn list(seqs: std::ops::Range<u64>, url: impl Fn(u64) -> String) -> Playlist {
        let head = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{}\n", seqs.start);
        parse_media(&(head + &seqs.map(|k| url(k) + "\n").collect::<String>())).unwrap()
    }

    /// Feed playlists to `p`, one a second (target duration 1 s), and return
    /// the segments taken as new from each: a "!" marks a hole before them.
    fn take(p: &mut Progress, t0: Instant, at: u64, l: &Playlist) -> String {
        let news = p.news(l, 1, t0 + Duration::from_secs(at));
        let new = &l.entries[news.from..];
        new.iter().for_each(|e| p.done(e, l.numbered));
        let names: Vec<_> = new.iter().map(|e| e.url.as_str()).collect();
        format!("{}{}", if news.hole { "!" } else { "" }, names.join(" "))
    }

    #[test]
    fn old_playlist_copy_has_nothing_new() {
        let (mut p, t) = (Progress::default(), Instant::now());
        let s = |k| format!("s{k}");
        assert_eq!(take(&mut p, t, 0, &list(6..9, s)), "s6 s7 s8");
        assert_eq!(take(&mut p, t, 1, &list(4..7, s)), ""); // from before we came
        assert_eq!(take(&mut p, t, 2, &list(7..10, s)), "s9");
        assert_eq!(take(&mut p, t, 3, &list(7..10, s)), ""); // unchanged
        assert_eq!(take(&mut p, t, 4, &list(12..15, s)), "s12 s13 s14"); // an outage
        assert_eq!(take(&mut p, t, 5, &list(7..10, s)), ""); // far behind, but known
        assert_eq!(take(&mut p, t, 60, &list(7..10, s)), ""); // and standing still
        assert_eq!(take(&mut p, t, 61, &list(13..16, s)), "s15");
    }

    #[test]
    fn restarted_count_is_recorded() {
        let (mut p, t) = (Progress::default(), Instant::now());
        let s = |k| format!("s{k}");
        assert_eq!(take(&mut p, t, 0, &list(90..93, s)), "s90 s91 s92");
        assert_eq!(take(&mut p, t, 1, &list(0..3, s)), "!s0 s1 s2"); // new names: at once
        for k in 3..40 {
            take(&mut p, t, k, &list(k - 2..k + 1, s));
        }
        // The same names again: once it is clear that the playlist moves on.
        for k in 0..5 {
            assert_eq!(take(&mut p, t, 40 + k, &list(k..k + 3, s)), "", "{k}");
        }
        assert_eq!(take(&mut p, t, 45, &list(5..8, s)), "!s5 s6 s7");
        assert_eq!(take(&mut p, t, 46, &list(6..9, s)), "s8");
        // And again soon after, when the new count is never far behind.
        for k in 0..5u64 {
            let l = list(k.saturating_sub(4)..k + 1, s);
            assert_eq!(take(&mut p, t, 47 + k, &l), "", "{k}");
        }
        assert_eq!(take(&mut p, t, 52, &list(1..6, s)), "!s1 s2 s3 s4 s5");
    }

    #[test]
    fn segments_go_by_number_not_address() {
        let (mut p, t) = (Progress::default(), Instant::now());
        // A token that is different in every playlist.
        assert_eq!(
            take(&mut p, t, 0, &list(1..4, |k| format!("s{k}?a"))).len(),
            14
        );
        assert_eq!(take(&mut p, t, 1, &list(1..4, |k| format!("s{k}?b"))), "");
        assert_eq!(
            take(&mut p, t, 2, &list(2..5, |k| format!("s{k}?c"))),
            "s4?c"
        );
        // Three file names used in turn.
        let (mut p, ring) = (Progress::default(), |k| format!("r{}", k % 3));
        assert_eq!(take(&mut p, t, 0, &list(0..3, ring)), "r0 r1 r2");
        assert_eq!(take(&mut p, t, 1, &list(1..4, ring)), "r0");
        assert_eq!(take(&mut p, t, 2, &list(2..5, ring)), "r1");
    }

    #[test]
    fn unnumbered_playlist_goes_by_address() {
        let (mut p, t) = (Progress::default(), Instant::now());
        let l = |seqs: std::ops::Range<u64>| {
            let names: String = seqs.map(|k| format!("s{k}\n")).collect();
            parse_media(&format!("#EXTM3U\n{names}")).unwrap()
        };
        assert_eq!(take(&mut p, t, 0, &l(6..9)), "s6 s7 s8");
        assert_eq!(take(&mut p, t, 1, &l(7..10)), "s9");
        assert_eq!(take(&mut p, t, 2, &l(6..9)), ""); // an old copy
        assert_eq!(take(&mut p, t, 3, &l(8..12)), "s10 s11");
        assert_eq!(take(&mut p, t, 4, &l(20..22)), "!s20 s21"); // an outage
    }

    #[test]
    fn byte_ranges_are_marked() {
        let l = parse_media("#EXTM3U\n#EXT-X-BYTERANGE:9@0\na.ts\nb.ts\n").unwrap();
        assert_eq!((l.entries[0].range, l.entries[1].range), (true, false));
    }

    #[test]
    fn web_page_is_not_a_playlist() {
        assert!(is_playlist("#EXTM3U\n#EXTINF:2,\na.ts\n"));
        assert!(is_playlist("\u{feff}#EXTM3U\n"));
        assert!(!is_playlist(
            "<html>\nMaintenance: no #EXTM3U today\n</html>"
        ));
        assert!(!is_playlist(""));
    }
}
