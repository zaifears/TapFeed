//! Rewrites a finished Tapo recording (MPEG-TS) as Matroska (.mkv) so its sound plays.
//!
//! The camera stores its microphone as G.711 under private MPEG-TS stream types (0x90
//! A-law, 0x91 mu-law) whose PES id says "MPEG audio": ffmpeg, and so mpv, VLC and
//! mpv.net, decode it as MP3 and play silence. Matroska has no such trap: the picture is
//! copied as it is (H.264) and the sound becomes plain 16-bit PCM, which every player
//! reads. The file grows by about 16 KB a second (the sound doubles, the picture does not).
//!
//! Pure Rust, no ffmpeg: the whole recording is read, split into frames and written again.

use std::io::Write;
use std::path::Path;

pub(crate) const H264: u8 = 0x1B;
const HEVC: u8 = 0x24;
const ALAW: u8 = 0x90;
const MULAW: u8 = 0x91;
/// A new cluster at least this often (block times are 16-bit milliseconds from it).
const CLUSTER_MAX_MS: i64 = 5_000;

/// What the remux found, for the log.
#[derive(Debug, PartialEq)]
pub struct Remuxed {
    pub video_frames: usize,
    pub audio_seconds: f64,
    pub duration_ms: i64,
}

struct Frame {
    track: u8,
    /// Milliseconds from the start of the recording.
    ms: i64,
    /// Decode order key (DTS for video), milliseconds.
    order_ms: i64,
    key: bool,
    data: Vec<u8>,
}

/// One elementary stream being reassembled from TS packets.
#[derive(Default)]
struct Pes {
    buf: Vec<u8>,
    started: bool,
}

/// Whether `data` (the start of a file) is a Tapo recording whose sound needs this remux.
pub fn needs_remux(path: &Path) -> bool {
    use std::io::Read;
    if path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() != Some("ts") {
        return false;
    }
    let mut head = Vec::new();
    let Ok(f) = std::fs::File::open(path) else { return false };
    if f.take(256 * 1024).read_to_end(&mut head).is_err() {
        return false;
    }
    match pmt(&head) {
        Some(streams) => {
            streams.iter().any(|&(t, _)| t == H264) && streams.iter().any(|&(t, _)| t == ALAW || t == MULAW)
        }
        None => false,
    }
}

/// `(stream_type, pid)` of every stream in the first program map table.
pub(crate) fn pmt(data: &[u8]) -> Option<Vec<(u8, u16)>> {
    let mut pmt_pid = None;
    for p in data.as_chunks::<188>().0 {
        if p[0] != 0x47 || p[1] & 0x40 == 0 {
            continue;
        }
        let pid = u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
        // Skip the pointer field to the section.
        let Some(s) = payload(p).and_then(|s| s.get(1 + usize::from(*s.first()?)..)) else { continue };
        if pid == 0 && pmt_pid.is_none() && s.len() >= 12 && s[0] == 0 {
            pmt_pid = Some(u16::from(s[10] & 0x1F) << 8 | u16::from(s[11]));
        } else if Some(pid) == pmt_pid && s.len() >= 12 && s[0] == 2 {
            let end = (3 + (usize::from(s[1] & 0x0F) << 8 | usize::from(s[2]))).saturating_sub(4).min(s.len());
            let mut j = 12 + (usize::from(s[10] & 0x0F) << 8 | usize::from(s[11]));
            let mut out = Vec::new();
            while j + 5 <= end {
                out.push((s[j], u16::from(s[j + 1] & 0x1F) << 8 | u16::from(s[j + 2])));
                j += 5 + (usize::from(s[j + 3] & 0x0F) << 8 | usize::from(s[j + 4]));
            }
            return Some(out);
        }
    }
    None
}

/// The payload of a TS packet, after any adaptation field.
pub(crate) fn payload(p: &[u8]) -> Option<&[u8]> {
    if p[3] & 0x10 == 0 {
        return None;
    }
    let at = if p[3] & 0x20 != 0 { 5 + usize::from(p[4]) } else { 4 };
    p.get(at..)
}

fn read_ts(b: &[u8]) -> i64 {
    (i64::from(b[0] >> 1) & 7) << 30 | i64::from(b[1]) << 22 | i64::from(b[2] >> 1) << 15 | i64::from(b[3]) << 7 | i64::from(b[4] >> 1)
}

/// PTS and DTS (90 kHz) and the payload of one complete PES packet.
pub(crate) fn parse_pes(pes: &[u8]) -> Option<(Option<i64>, Option<i64>, &[u8])> {
    if pes.len() < 9 || pes[..3] != [0, 0, 1] {
        return None;
    }
    let flags = pes[7] >> 6;
    let body = pes.get(9 + usize::from(pes[8])..)?;
    let pts = (flags & 2 != 0 && pes.len() >= 14).then(|| read_ts(&pes[9..14]));
    let dts = (flags == 3 && pes.len() >= 19).then(|| read_ts(&pes[14..19]));
    Some((pts, dts, body))
}

/// Unwraps 33-bit timestamps into a steady count from the first one seen.
pub(crate) struct Clock {
    pub(crate) first: Option<i64>,
    pub(crate) last: i64,
}

impl Clock {
    pub(crate) fn ms(&mut self, t: i64) -> i64 {
        const WRAP: i64 = 1 << 33;
        let first = *self.first.get_or_insert(t);
        let mut rel = (t - first).rem_euclid(WRAP);
        // Up to a few seconds early (audio before the first picture, B-frames) is not a wrap.
        if rel > WRAP - 90_000 * 10 {
            rel -= WRAP;
        }
        // Keep counting across a wrap of the 33-bit clock.
        while rel + WRAP / 2 < self.last {
            rel += WRAP;
        }
        self.last = self.last.max(rel);
        rel / 90
    }
}

/// NAL units of an Annex B access unit (without start codes).
pub(crate) fn nals(au: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut e = starts.get(n + 1).map_or(au.len(), |&next| next - 3);
        // A 4-byte start code leaves a zero at the end of the previous unit.
        while e > s && au[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&au[s..e]);
        }
    }
    out
}

fn mulaw(b: u8) -> i16 {
    let b = !b;
    let exp = (b >> 4) & 7;
    let mag = ((i32::from(b & 0x0F) << 3) + 0x84) << exp;
    let v = mag - 0x84;
    (if b & 0x80 != 0 { -v } else { v }) as i16
}

fn alaw(b: u8) -> i16 {
    let b = b ^ 0x55;
    let exp = (b >> 4) & 7;
    let man = i32::from(b & 0x0F);
    let v = if exp == 0 { (man << 4) + 8 } else { ((man << 4) + 0x108) << (exp - 1) };
    (if b & 0x80 != 0 { v } else { -v }) as i16
}

/// Picture size from an H.264 SPS, if it can be read.
fn sps_size(sps: &[u8]) -> Option<(u32, u32)> {
    // Drop emulation prevention bytes (00 00 03).
    let mut raw = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for &b in sps.get(1..)? {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        raw.push(b);
    }
    let mut r = Bits { d: &raw, pos: 0 };
    let profile = r.u(8)?;
    r.u(16)?; // constraint flags, level
    r.ue()?; // sps id
    let mut chroma = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.u(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.u(1)?;
        if r.u(1)? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.u(1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.u(1)?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.u(1)?;
    let w = r.ue()? + 1;
    let h = r.ue()? + 1;
    let frame_mbs_only = r.u(1)?;
    if frame_mbs_only == 0 {
        r.u(1)?;
    }
    r.u(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.u(1)? == 1 {
        (cl, cr, ct, cb) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
    }
    let (cx, cy) = if chroma == 0 { (1, 2 - frame_mbs_only) } else { (2, 2 * (2 - frame_mbs_only)) };
    let width = (w * 16).checked_sub(cx * (cl + cr))?;
    let height = ((2 - frame_mbs_only) * h * 16).checked_sub(cy * (ct + cb))?;
    Some((width, height))
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.d.get(self.pos / 8)?;
            v = v << 1 | u32::from(byte >> (7 - self.pos % 8) & 1);
            self.pos += 1;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.u(zeros)?)
    }
    fn se(&mut self) -> Option<i64> {
        let k = i64::from(self.ue()?);
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -k / 2 })
    }
}

// ---------------------------------------------------------------- EBML writing

fn id(out: &mut Vec<u8>, id: u32) {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count();
    out.extend_from_slice(&b[skip..]);
}

fn size(out: &mut Vec<u8>, n: u64) {
    // Smallest length that holds n (all ones is reserved for "unknown").
    let mut len = 1;
    while len < 8 && n >= (1u64 << (7 * len)) - 1 {
        len += 1;
    }
    let v = n | 1u64 << (7 * len);
    out.extend_from_slice(&v.to_be_bytes()[8 - len..]);
}

fn el(out: &mut Vec<u8>, eid: u32, body: &[u8]) {
    id(out, eid);
    size(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn el_uint(out: &mut Vec<u8>, eid: u32, v: u64) {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(7);
    el(out, eid, &b[skip..]);
}

fn el_float(out: &mut Vec<u8>, eid: u32, v: f64) {
    el(out, eid, &v.to_be_bytes());
}

/// Reads `src` (a finished Tapo .ts) and writes `dst` (.mkv). Errors leave `dst` partial;
/// the caller writes to a temporary name.
pub fn ts_to_mkv(src: &Path, dst: &Path) -> Result<Remuxed, String> {
    let data = std::fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let streams = pmt(&data).ok_or("no stream table")?;
    let video_pid = match streams.iter().find(|s| s.0 == H264 || s.0 == HEVC) {
        Some(&(H264, pid)) => pid,
        Some(_) => return Err("H.265 picture: left as it is".into()),
        None => return Err("no picture".into()),
    };
    let (audio_type, audio_pid) = *streams.iter().find(|s| s.0 == ALAW || s.0 == MULAW).ok_or("no camera sound")?;
    let decode: fn(u8) -> i16 = if audio_type == MULAW { mulaw } else { alaw };

    let mut video = Pes::default();
    let mut audio = Pes::default();
    let mut raw_video: Vec<(i64, i64, Vec<u8>)> = Vec::new(); // (pts, dts, access unit)
    let mut raw_audio: Vec<(i64, Vec<u8>)> = Vec::new(); // (pts, G.711 bytes)
    let mut take = |pes: &mut Pes, is_video: bool| {
        if !pes.started {
            return;
        }
        if let Some((Some(pts), dts, body)) = parse_pes(&pes.buf) {
            if is_video {
                raw_video.push((pts, dts.unwrap_or(pts), body.to_vec()));
            } else {
                raw_audio.push((pts, body.to_vec()));
            }
        }
        pes.buf.clear();
        pes.started = false;
    };
    let mut i = 0;
    while i + 188 <= data.len() {
        if data[i] != 0x47 {
            i += data[i + 1..].iter().position(|&b| b == 0x47).map_or(data.len(), |n| n + 1);
            continue;
        }
        let p = &data[i..i + 188];
        i += 188;
        let pid = u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
        let is_video = pid == video_pid;
        if !is_video && pid != audio_pid {
            continue;
        }
        let Some(body) = payload(p) else { continue };
        let pes = if is_video { &mut video } else { &mut audio };
        if p[1] & 0x40 != 0 {
            take(pes, is_video);
            pes.started = true;
        }
        if pes.started {
            pes.buf.extend_from_slice(body);
        }
    }
    take(&mut video, true);
    take(&mut audio, false);

    // Codec setup from the first SPS and PPS.
    let (mut sps, mut pps) = (None, None);
    for (_, _, au) in &raw_video {
        for n in nals(au) {
            match n[0] & 0x1F {
                7 if sps.is_none() => sps = Some(n.to_vec()),
                8 if pps.is_none() => pps = Some(n.to_vec()),
                _ => {}
            }
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }
    let (sps, pps) = (sps.ok_or("no SPS")?, pps.ok_or("no PPS")?);
    if sps.len() < 4 {
        return Err("short SPS".into());
    }

    // Frames on one clock: the first picture is time zero.
    let mut clock = Clock { first: raw_video.first().map(|v| v.1), last: 0 };
    let mut frames = Vec::with_capacity(raw_video.len() + raw_audio.len());
    for (pts, dts, au) in raw_video {
        let mut key = false;
        let mut out = Vec::with_capacity(au.len() + 16);
        for n in nals(&au) {
            match n[0] & 0x1F {
                9 => continue, // access unit delimiter: not used in Matroska
                5 => key = true,
                _ => {}
            }
            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
            out.extend_from_slice(n);
        }
        if out.is_empty() {
            continue;
        }
        let order_ms = clock.ms(dts);
        let ms = clock.ms(pts);
        frames.push(Frame { track: 1, ms, order_ms, key, data: out });
    }
    let video_frames = frames.len();
    let mut audio_bytes = 0usize;
    let (mut first_audio, mut last_audio) = (None, 0);
    for (pts, g711) in raw_audio {
        let ms = clock.ms(pts);
        if ms < 0 {
            continue; // sound from before the first picture
        }
        first_audio.get_or_insert(pts);
        last_audio = pts;
        audio_bytes += g711.len();
        let pcm: Vec<u8> = g711.iter().flat_map(|&b| decode(b).to_le_bytes()).collect();
        frames.push(Frame { track: 2, ms, order_ms: ms, key: true, data: pcm });
    }
    if video_frames == 0 {
        return Err("no pictures".into());
    }
    // The sample rate the camera used: 8 or 16 kHz, from bytes per second of sound.
    let span = first_audio.map_or(0.0, |f| (last_audio - f) as f64 / 90_000.0);
    let rate = if span > 1.0 && audio_bytes as f64 / span > 12_000.0 { 16_000.0 } else { 8_000.0 };
    // Stable sort: video keeps its decode order, sound slots in by time.
    frames.sort_by_key(|f| f.order_ms);
    let duration_ms = frames.iter().map(|f| f.ms).max().unwrap_or(0) + 40;

    // Clusters: one per keyframe (and at least every few seconds), cue for each keyframe.
    let mut clusters: Vec<Vec<u8>> = Vec::new();
    let mut cue_times: Vec<(i64, usize)> = Vec::new(); // (time, cluster index)
    let mut body: Vec<u8> = Vec::new();
    let mut cluster_ms: Option<i64> = None;
    let flush = |body: &mut Vec<u8>, cluster_ms: i64, clusters: &mut Vec<Vec<u8>>| {
        if body.is_empty() {
            return;
        }
        let mut c = Vec::with_capacity(body.len() + 16);
        let mut inner = Vec::new();
        el_uint(&mut inner, 0xE7, cluster_ms.max(0) as u64);
        inner.append(body);
        el(&mut c, 0x1F43_B675, &inner);
        clusters.push(c);
    };
    for f in &frames {
        let start_new = match cluster_ms {
            None => true,
            Some(c) => (f.track == 1 && f.key) || f.ms - c > CLUSTER_MAX_MS || f.ms < c - 30_000,
        };
        if start_new {
            if let Some(c) = cluster_ms {
                flush(&mut body, c, &mut clusters);
            }
            let c = f.ms.max(0);
            cluster_ms = Some(c);
            if f.track == 1 && f.key {
                cue_times.push((c, clusters.len()));
            }
        }
        let rel = (f.ms - cluster_ms.unwrap_or(0)).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
        let mut block = Vec::with_capacity(f.data.len() + 4);
        size(&mut block, u64::from(f.track));
        block.extend_from_slice(&rel.to_be_bytes());
        block.push(if f.key { 0x80 } else { 0 });
        block.extend_from_slice(&f.data);
        el(&mut body, 0xA3, &block);
    }
    if let Some(c) = cluster_ms {
        flush(&mut body, c, &mut clusters);
    }
    drop(frames);

    // Header elements, then positions (from the start of the segment's data).
    let mut info = Vec::new();
    {
        let mut b = Vec::new();
        el_uint(&mut b, 0x2A_D7B1, 1_000_000);
        el(&mut b, 0x4D80, b"TapFeed");
        el(&mut b, 0x5741, b"TapFeed");
        el_float(&mut b, 0x4489, duration_ms as f64);
        el(&mut info, 0x1549_A966, &b);
    }
    let mut tracks = Vec::new();
    {
        let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);
        let mut v = Vec::new();
        el_uint(&mut v, 0xD7, 1);
        el_uint(&mut v, 0x73C5, 1);
        el_uint(&mut v, 0x83, 1);
        el_uint(&mut v, 0x9C, 0);
        el(&mut v, 0x86, b"V_MPEG4/ISO/AVC");
        el(&mut v, 0x63A2, &avcc);
        if let Some((w, h)) = sps_size(&sps) {
            let mut dims = Vec::new();
            el_uint(&mut dims, 0xB0, u64::from(w));
            el_uint(&mut dims, 0xBA, u64::from(h));
            el(&mut v, 0xE0, &dims);
        }
        let mut a = Vec::new();
        el_uint(&mut a, 0xD7, 2);
        el_uint(&mut a, 0x73C5, 2);
        el_uint(&mut a, 0x83, 2);
        el_uint(&mut a, 0x9C, 0);
        el(&mut a, 0x86, b"A_PCM/INT/LIT");
        let mut snd = Vec::new();
        el_float(&mut snd, 0xB5, rate);
        el_uint(&mut snd, 0x9F, 1);
        el_uint(&mut snd, 0x6264, 16);
        el(&mut a, 0xE1, &snd);
        let mut t = Vec::new();
        el(&mut t, 0xAE, &v);
        el(&mut t, 0xAE, &a);
        el(&mut tracks, 0x1654_AE6B, &t);
    }
    // SeekHead has a fixed size (8-byte positions), so everything after it can be placed.
    let seek_entry = |out: &mut Vec<u8>, target: u32, pos: u64| {
        let mut s = Vec::new();
        let mut tid = Vec::new();
        id(&mut tid, target);
        el(&mut s, 0x53AB, &tid);
        el(&mut s, 0x53AC, &pos.to_be_bytes());
        el(out, 0x4DBB, &s);
    };
    let build_seek = |info_at: u64, tracks_at: u64, cues_at: u64| {
        let mut s = Vec::new();
        seek_entry(&mut s, 0x1549_A966, info_at);
        seek_entry(&mut s, 0x1654_AE6B, tracks_at);
        seek_entry(&mut s, 0x1C53_BB6B, cues_at);
        let mut out = Vec::new();
        el(&mut out, 0x114D_9B74, &s);
        out
    };
    let seek_len = build_seek(0, 0, 0).len() as u64;
    let info_at = seek_len;
    let tracks_at = info_at + info.len() as u64;
    let cues_at = tracks_at + tracks.len() as u64;
    // Cue positions depend on the cues' own size: settle it by iterating (sizes only grow).
    let build_cues = |first_cluster: u64| {
        let mut offsets = Vec::with_capacity(clusters.len());
        let mut at = first_cluster;
        for c in &clusters {
            offsets.push(at);
            at += c.len() as u64;
        }
        let mut b = Vec::new();
        for &(t, idx) in &cue_times {
            let mut pos = Vec::new();
            el_uint(&mut pos, 0xF7, 1);
            el_uint(&mut pos, 0xF1, offsets[idx]);
            let mut point = Vec::new();
            el_uint(&mut point, 0xB3, t as u64);
            el(&mut point, 0xB7, &pos);
            el(&mut b, 0xBB, &point);
        }
        let mut out = Vec::new();
        el(&mut out, 0x1C53_BB6B, &b);
        out
    };
    let mut cues = build_cues(cues_at);
    loop {
        let next = build_cues(cues_at + cues.len() as u64);
        if next.len() == cues.len() {
            cues = next;
            break;
        }
        cues = next;
    }
    let seek = build_seek(info_at, tracks_at, cues_at);
    let segment_len = seek.len() + info.len() + tracks.len() + cues.len() + clusters.iter().map(Vec::len).sum::<usize>();

    let mut ebml = Vec::new();
    {
        let mut b = Vec::new();
        el_uint(&mut b, 0x4286, 1);
        el_uint(&mut b, 0x42F7, 1);
        el_uint(&mut b, 0x42F2, 4);
        el_uint(&mut b, 0x42F3, 8);
        el(&mut b, 0x4282, b"matroska");
        el_uint(&mut b, 0x4287, 4);
        el_uint(&mut b, 0x4285, 2);
        el(&mut ebml, 0x1A45_DFA3, &b);
    }
    id(&mut ebml, 0x1853_8067);
    size(&mut ebml, segment_len as u64);

    let f = std::fs::File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
    let write_err = |e: std::io::Error| format!("write {}: {e}", dst.display());
    for part in [&ebml, &seek, &info, &tracks, &cues] {
        w.write_all(part).map_err(write_err)?;
    }
    for c in &clusters {
        w.write_all(c).map_err(write_err)?;
    }
    w.flush().map_err(write_err)?;
    Ok(Remuxed {
        video_frames,
        audio_seconds: audio_bytes as f64 / rate,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g711_matches_the_standard_tables() {
        // Silence and the extremes of both laws (ITU-T G.711).
        assert_eq!(mulaw(0xFF), 0);
        assert_eq!(mulaw(0x7F), 0);
        assert_eq!(mulaw(0x00), -32124);
        assert_eq!(mulaw(0x80), 32124);
        assert_eq!(alaw(0xD5), 8);
        assert_eq!(alaw(0x55), -8);
        assert_eq!(alaw(0xAA), 32256);
        assert_eq!(alaw(0x2A), -32256);
    }

    #[test]
    fn ebml_sizes_use_the_shortest_form() {
        let enc = |n| {
            let mut v = Vec::new();
            size(&mut v, n);
            v
        };
        assert_eq!(enc(0), vec![0x80]);
        assert_eq!(enc(126), vec![0xFE]);
        assert_eq!(enc(127), vec![0x40, 0x7F]); // 0xFF would mean "unknown"
        assert_eq!(enc(300), vec![0x41, 0x2C]);
    }

    #[test]
    fn annex_b_splits_into_units() {
        let au = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x65, 9];
        let n = nals(&au);
        assert_eq!(n, vec![&[0x09, 0xF0][..], &[0x67, 1, 2][..], &[0x65, 9][..]]);
    }

    #[test]
    fn clock_survives_the_33_bit_wrap() {
        let mut c = Clock { first: Some((1 << 33) - 90_000), last: 0 };
        assert_eq!(c.ms((1 << 33) - 90_000), 0);
        assert_eq!(c.ms(90_000), 2_000);
        assert_eq!(c.ms((1 << 33) - 90_000 - 9_000), -100); // a little early is not a wrap
    }

    /// `TAPFEED_CLIP=<a downloaded .ts> cargo test -- --ignored remux_real_clip`
    #[test]
    #[ignore]
    fn remux_real_clip() {
        let src = std::env::var("TAPFEED_CLIP").expect("set TAPFEED_CLIP");
        let dst = std::env::temp_dir().join("tapfeed-remux-test.mkv");
        assert!(needs_remux(Path::new(&src)));
        let t = std::time::Instant::now();
        let r = ts_to_mkv(Path::new(&src), &dst).unwrap();
        println!("{r:?} in {:?} -> {}", t.elapsed(), dst.display());
    }
}
