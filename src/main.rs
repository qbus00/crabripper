//! crabripper — a Rust port of streamripper.
//!
//! Records shoutcast/icecast streams (HTTP/HTTPS) to per-track files, reading
//! ICY inline metadata to split on track boundaries. Aims for CLI/behaviour
//! parity with the C fork while using idiomatic, modern Rust underneath.

mod cli;
mod codeset;
mod conn;
mod cue;
mod decode;
mod external;
mod frames;
mod hls;
mod http;
mod icy;
mod id3;
mod ogg;
mod recorder;
mod relay;
mod rules;
mod source;
mod split;
mod url;
mod util;
mod wav;

use cli::{Config, Parsed};
use source::Source;
use std::io;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use util::{printable, RetryLog};

/// Longest wait between attempts while a stream is down at the start: every
/// second waited after it comes back up is missing from the recording.
const START_RETRY_MAX: Duration = Duration::from_secs(5);
/// Wait before each attempt to reconnect after a drop.
const RECONNECT_WAIT: Duration = Duration::from_secs(2);

fn main() {
    let parsed = match cli::parse(std::env::args().collect::<Vec<_>>()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let cfg = match parsed {
        Parsed::Run(c) => c,
        Parsed::Exit(code) => std::process::exit(code),
    };
    if !cfg.quiet {
        for note in cfg.no_effect_notes() {
            eprintln!("note: {note}");
        }
    }

    // The -l clock starts now (connecting counts), and arms the watchdog that
    // cuts every socket once the run time is over — shared by all streams.
    install_stop_signals();

    let start = Instant::now();
    let deadline = cfg
        .length
        .and_then(|l| start.checked_add(Duration::from_secs(l)));
    if let Some(d) = deadline {
        conn::set_deadline(d);
    }

    let streams = cfg.streams();
    if let [one] = streams.as_slice() {
        if let Err(e) = run(one, start, deadline) {
            eprintln!("error: {}", printable(&e));
            std::process::exit(1);
        }
        return;
    }

    // Several URLs: record them all at once, one thread each, every console
    // line tagged with the stream's number. Exit 1 if any of them failed.
    if !cfg.quiet {
        eprintln!("Recording {} streams in parallel", streams.len());
    }
    let failed = std::thread::scope(|sc| {
        let handles: Vec<_> = streams
            .iter()
            .enumerate()
            .map(|(i, c)| {
                sc.spawn(move || {
                    util::set_log_tag(format!("[{}] ", i + 1));
                    let r = run(c, start, deadline);
                    if let Err(e) = &r {
                        elog!("error: {}", printable(e));
                    }
                    r.is_err()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(true))
            .filter(|&f| f)
            .count()
    });
    if failed > 0 {
        eprintln!("error: {failed} of {} streams failed", streams.len());
        std::process::exit(1);
    }
}

/// SIGINT / SIGTERM / SIGHUP: the first stops the run gracefully (every
/// stream finishes its files as at the -l end time); a second quits at once.
#[cfg(unix)]
fn install_stop_signals() {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = match signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  ! cannot install signal handlers ({e}); a signal will stop at once");
            return;
        }
    };
    std::thread::spawn(move || {
        let mut first = true;
        for sig in signals.forever() {
            if first {
                first = false;
                eprintln!("signal {sig}: stopping — finishing files (signal again to quit now)");
                conn::request_stop();
            } else {
                eprintln!("signal {sig}: quitting now");
                std::process::exit(128 + sig);
            }
        }
    });
}

/// Windows: Ctrl+C / Ctrl+Break (SIGINT, SIGBREAK via the C runtime) and
/// SIGTERM. The first sets a flag a watcher turns into a graceful stop; a
/// second exits at once (signal-hook's two-stage pattern; Windows has no
/// signal iterator).
#[cfg(windows)]
fn install_stop_signals() {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::flag;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let hit = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM] {
        // order matters: the exit check must see the flag of the previous signal
        let ok = flag::register_conditional_shutdown(sig, 130, Arc::clone(&hit))
            .and_then(|_| flag::register(sig, Arc::clone(&hit)));
        if let Err(e) = ok {
            eprintln!("  ! cannot install signal handlers ({e}); a signal will stop at once");
            return;
        }
    }
    std::thread::spawn(move || {
        while !hit.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("Ctrl+C: stopping — finishing files (Ctrl+C again to quit now)");
        conn::request_stop();
    });
}

fn run(cfg: &Config, start: Instant, deadline: Option<Instant>) -> Result<(), String> {
    let say = |m: &str| {
        if !cfg.quiet {
            elog!("{m}");
        }
    };

    if cfg.debug {
        elog!(
            "[debug] url={} ua={:?} timeout={}s reconnect={} ssl_verify={}",
            cfg.url,
            cfg.user_agent,
            cfg.timeout,
            !cfg.no_reconnect,
            cfg.ssl_verify
        );
    }

    say(&format!("Connecting to {} ...", printable(&cfg.url)));
    // A malformed URL can never work: fail at once rather than retrying it.
    url::parse(&cfg.url)?;
    // With a run time (-l), a stream that is down at the start is retried
    // until it comes up or the time is over — a scheduled recording should
    // catch the rest of the show, not give up. Without -l (or with -c) the
    // first failure is final, as in streamripper.
    let mut wait = Duration::from_secs(1);
    let mut last_err: Option<String> = None; // the real cause, for the final message
    let mut retries = RetryLog::new("cannot start");
    let (body, info) = loop {
        match http::open_stream(&cfg.url, cfg) {
            Ok(opened) => break opened,
            Err(e) => {
                if conn::stop_requested() {
                    return Err("stopped before the stream started".to_string());
                }
                let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                if left.is_some_and(|l| l.is_zero()) {
                    return Err(format!(
                        "run time limit (-l) reached before the stream started (last error: {})",
                        last_err.unwrap_or(e)
                    ));
                }
                let Some(left) = left.filter(|_| !cfg.no_reconnect) else {
                    return Err(e);
                };
                retries.fail(&e);
                last_err = Some(e);
                wait = (wait * 2).min(START_RETRY_MAX);
                conn::sleep(wait.min(left));
            }
        }
    };
    if info.final_url != cfg.url {
        say(&format!("  -> {}", printable(&info.final_url)));
    }

    if info.is_hls {
        say("HLS (.m3u8) stream detected");
        drop(body); // the HLS ripper re-fetches the playlist as a whole body
                    // From the original address: what it redirects to may stop working.
        return hls::rip(&cfg.url, cfg, deadline);
    }

    say(&format!(
        "stream: {}",
        if info.name.is_empty() {
            "(unnamed)".to_string()
        } else {
            printable(&info.name)
        }
    ));
    say(&format!(
        "content-type: {} -> .{}",
        if info.content_type.is_empty() {
            "(none)".to_string()
        } else {
            printable(&info.content_type)
        },
        info.ext
    ));
    if let Some(br) = info.bitrate {
        say(&format!("declared bitrate: {br}"));
    }
    say(&format!("metadata interval: {}", info.metaint));

    let relay = start_relay(cfg, &info);

    // FLAC/Ogg specifics: native FLAC -> .flac; FLAC carried in Ogg -> .oga
    // (detected by sniffing the first bytes). FLAC is captured whole (never split).
    let mut src = Source::new(body);
    let mut ext = info.ext.clone();
    let mut no_split = ext == "flac";
    if ext == "ogg" && has_flac(src.peek(64).unwrap_or_default()) {
        ext = "oga".to_string();
        no_split = true;
        say("Ogg stream carries FLAC -> .oga (captured whole)");
    }

    let rec = recorder::Recorder::new(cfg, &info.name, &ext, info.bitrate.unwrap_or(128), no_split)
        .map_err(|e| e.to_string())?;
    // The stream was down when the recording was due to start: note how much
    // of the beginning is missing.
    if let Some(why) = &last_err {
        rec.mark_late_start(start.elapsed(), why);
    }

    // -E external metadata source (overrides ICY metadata when present). Held
    // for the whole run; dropping it kills the command.
    let external = match &cfg.external_cmd {
        Some(cmd) => {
            say(&format!("external metadata: {cmd}"));
            Some(external::spawn(cmd).map_err(|e| format!("-E: {e}"))?)
        }
        None => None,
    };

    let mut rip = Rip {
        cfg,
        rec,
        relay,
        ext_meta: external.as_ref().map(|x| &x.rx),
        total: 0,
        deadline,
        max_bytes: cfg.max_megabytes.map(|m| m.saturating_mul(1024 * 1024)),
    };
    // The first connection is already open; on a drop, reconnect and continue
    // the same recording — unless -c (no_reconnect) or the time/size limit is
    // reached.
    let mut next = Some((src, info.metaint));
    while let Some((mut src, metaint)) = next.take() {
        next = match rip.connection(&mut src, metaint, &ext)? {
            StopReason::Done => None,
            StopReason::Disconnected(_) if cfg.no_reconnect || rip.expired() => None,
            StopReason::Disconnected(why) => {
                drop(src);
                rip.reconnect(&why)?
            }
        };
    }

    let total = rip.finish()?;
    drop(external);
    say(&format!(
        "done ({:.0}s, {} KB).",
        start.elapsed().as_secs_f64(),
        total / 1024
    ));
    Ok(())
}

/// The optional relay server (-r); a relay that cannot start is reported and
/// skipped, never worth losing the recording over.
fn start_relay(cfg: &Config, info: &http::StreamInfo) -> Option<relay::Relay> {
    let port = cfg.relay_port?;
    let ip = cfg.relay_ip.clone().unwrap_or_default();
    match relay::Relay::start(
        &ip,
        port,
        !cfg.no_port_scan,
        cfg.max_relay,
        info.name.clone(),
        info.content_type.clone(),
    ) {
        Ok(r) => {
            let host = if ip.is_empty() || ip == "0.0.0.0" {
                "127.0.0.1"
            } else {
                &ip
            };
            if !cfg.quiet {
                elog!("relay: http://{host}:{}", r.port);
            }
            if let Some(pl) = &cfg.relay_playlist {
                let _ = std::fs::write(pl, format!("http://{host}:{}\n", r.port));
            }
            Some(r)
        }
        Err(e) => {
            elog!("  ! relay disabled: {e}");
            None
        }
    }
}

enum StopReason {
    Done,                 // -l / -M reached, or a stop signal — stop for good
    Disconnected(String), // stream ended, dropped or errored (why) — reconnect unless -c
}

const ENDED: &str = "stream ended by the server";

/// How much audio without metadata to handle at a time: -M and --split-size
/// stop and cut between pieces.
const PIECE: usize = 16 * 1024;

/// One stream's recording, across however many connections it takes: what
/// the ripping loops share. Network errors end a connection (and trigger a
/// reconnect); only local errors (disk) are fatal.
struct Rip<'a> {
    cfg: &'a Config,
    rec: recorder::Recorder,
    relay: Option<relay::Relay>,
    /// Titles from the -E command; when set, ICY titles are ignored.
    ext_meta: Option<&'a Receiver<String>>,
    /// Audio bytes received so far (for -M).
    total: u64,
    deadline: Option<Instant>,
    max_bytes: Option<u64>,
}

impl Rip<'_> {
    fn say(&self, m: &str) {
        if !self.cfg.quiet {
            elog!("{m}");
        }
    }

    /// Is the run over (-l, -M, or a stop signal)?
    fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
            || conn::stop_requested()
            || self.max_bytes.is_some_and(|mb| self.total >= mb)
    }

    /// Why this connection is over, if it is: `Ok(true)` means data arrived.
    /// A read failure (reset, timeout, TLS close) is a disconnect, not the
    /// end — unless the run is over (the watchdog closes sockets at the
    /// deadline).
    fn stopped(&self, read: io::Result<bool>) -> Option<StopReason> {
        match read {
            Ok(true) => None,
            Ok(false) => Some(StopReason::Disconnected(ENDED.into())),
            Err(_) if self.expired() => Some(StopReason::Done),
            Err(e) => {
                let why = format!("connection error: {}", printable(&e.to_string()));
                self.say(&format!("  ! {why}"));
                Some(StopReason::Disconnected(why))
            }
        }
    }

    /// Record (and relay) a piece of audio.
    fn audio(&mut self, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        self.total += data.len() as u64;
        self.rec.write_audio(data).map_err(|e| e.to_string())?;
        if let Some(r) = &self.relay {
            r.broadcast(data);
        }
        Ok(())
    }

    /// A track title. `always`: start a new track even when the title repeats
    /// (Ogg: every logical stream is a new track).
    fn title(&mut self, title: &str, always: bool) -> Result<(), String> {
        if let Some(r) = &self.relay {
            r.set_title(title);
        }
        let done = if always {
            self.rec.roll_track(title)
        } else {
            self.rec.on_title(title)
        };
        done.map_err(|e| e.to_string())
    }

    /// Apply any pending titles from the external metadata command (-E).
    fn drain_external(&mut self) -> Result<(), String> {
        let Some(rx) = self.ext_meta else {
            return Ok(());
        };
        while let Ok(t) = rx.try_recv() {
            let t = self.cfg.rules.apply(&t);
            if !t.is_empty() {
                self.title(&t, false)?;
            }
        }
        Ok(())
    }

    /// One connection's worth of ripping. Returns why it stopped.
    fn connection(
        &mut self,
        src: &mut Source,
        metaint: usize,
        ext: &str,
    ) -> Result<StopReason, String> {
        let stop = if ext == "ogg" {
            self.ogg(src)
        } else if metaint > 0 {
            self.icy(src, metaint)
        } else {
            self.plain(src)
        }?;
        self.flush()?; // it may be long until the stream is back
        Ok(stop)
    }

    /// Get the audio recorded so far into the files. The loops below do this
    /// whenever they are about to wait for the network, so audio is held back
    /// only while there is more to add to it.
    fn flush(&mut self) -> Result<(), String> {
        self.rec.flush().map_err(|e| e.to_string())
    }

    /// The next `n` bytes of `src`, or fewer with the reason why.
    fn block<'s>(
        &mut self,
        src: &'s mut Source,
        n: usize,
    ) -> Result<(&'s [u8], io::Result<bool>), String> {
        if src.buffered() < n {
            self.flush()?;
        }
        Ok(src.block(n))
    }

    /// The next bytes of `src`, whatever there is.
    fn some<'s>(&mut self, src: &'s mut Source) -> Result<(&'s [u8], io::Result<bool>), String> {
        if src.buffered() == 0 {
            self.flush()?;
        }
        Ok(src.some(PIECE))
    }

    /// Ogg: split on logical-stream boundaries, titles from the stream itself.
    fn ogg(&mut self, src: &mut Source) -> Result<StopReason, String> {
        self.say("(ogg — splitting on logical-stream boundaries)");
        let mut splitter = ogg::OggSplitter::new();
        loop {
            if self.expired() {
                return Ok(StopReason::Done);
            }
            let (data, any) = self.some(src)?;
            if let Some(stop) = self.stopped(any) {
                return Ok(stop);
            }
            for ev in splitter.push(data) {
                if let Some(title) = &ev.title {
                    self.title(title, true)?;
                }
                self.audio(&ev.bytes)?;
            }
        }
    }

    /// ICY: `metaint` audio bytes, then a metadata block, repeated.
    fn icy(&mut self, src: &mut Source, metaint: usize) -> Result<StopReason, String> {
        loop {
            if self.expired() {
                return Ok(StopReason::Done);
            }
            let (audio, full) = self.block(src, metaint)?;
            // Keep whatever audio arrived, even if the connection then dropped.
            self.audio(audio)?;
            if let Some(stop) = self.stopped(full) {
                return Ok(stop);
            }
            self.drain_external()?;
            // The metadata block: a length byte (in 16-byte units), then text.
            let (units, full) = self.block(src, 1)?;
            if let Some(stop) = self.stopped(full) {
                return Ok(stop);
            }
            let len = usize::from(units[0]) * 16;
            if len > 0 {
                let (meta, full) = self.block(src, len)?;
                if let Some(stop) = self.stopped(full) {
                    return Ok(stop);
                }
                self.icy_title(meta)?;
            }
        }
    }

    /// The title in an ICY metadata block, unless -E is driving the titles.
    fn icy_title(&mut self, meta: &[u8]) -> Result<(), String> {
        if self.ext_meta.is_some() {
            return Ok(());
        }
        let Some(raw) = icy::stream_title_raw(meta) else {
            return Ok(());
        };
        let title = codeset::decode(raw, self.cfg.codeset_metadata.as_deref());
        let title = self.cfg.rules.apply(&title);
        if title.is_empty() {
            return Ok(());
        }
        self.title(&title, false)
    }

    /// No metadata: one file (titles only from -E).
    fn plain(&mut self, src: &mut Source) -> Result<StopReason, String> {
        self.say("(no ICY metadata — recording a single file)");
        loop {
            if self.expired() {
                return Ok(StopReason::Done);
            }
            let (audio, any) = self.some(src)?;
            if let Some(stop) = self.stopped(any) {
                return Ok(stop);
            }
            self.audio(audio)?;
            self.drain_external()?;
        }
    }

    /// The connection dropped (`why`): try again every few seconds until the
    /// stream is back (`Some`: the new connection) or the run is over.
    fn reconnect(&mut self, why: &str) -> Result<Option<(Source, usize)>, String> {
        self.rec.mark_drop(why);
        self.say("stream dropped — reconnecting ...");
        let mut retries = RetryLog::new("reconnect failed");
        loop {
            conn::sleep(RECONNECT_WAIT);
            if self.expired() {
                return Ok(None);
            }
            match http::open_stream(&self.cfg.url, self.cfg) {
                // The new connection may use a different metadata interval.
                Ok((body, info)) => {
                    self.rec.mark_resume().map_err(|e| e.to_string())?;
                    return Ok(Some((Source::new(body), info.metaint)));
                }
                Err(e) => {
                    retries.fail(&e);
                }
            }
        }
    }

    /// Finish the files; returns the audio bytes recorded.
    fn finish(mut self) -> Result<u64, String> {
        self.rec.finish().map_err(|e| e.to_string())?;
        Ok(self.total)
    }
}

/// Sniff the first bytes of an Ogg body for the FLAC signature (FLAC-in-Ogg).
fn has_flac(b: &[u8]) -> bool {
    b.windows(4).any(|w| w == b"FLAC")
}
