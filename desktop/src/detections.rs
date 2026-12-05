//! Detection boxes as the Tapo app draws them - H.264 SEI tagged as "TPLINKMARKERBOX."
//! Types are borrowed from TapoNVR project: https://github.com/loorisr/TapoNVR/blob/main/src/detection_rtsp.go

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use crate::remux::{parse_pes, payload, pmt, Clock, H264};

const MARKER: &[u8] = b"TPLINKMARKERBOX.";
const SPAN_GAP_MS: i64 = 1_000;
const BOX_HOLD_MS: i64 = 500;
/// TS packet chunk size (348 * 188 = 65,424 bytes) for streaming reads with O(1) RAM.
const TS_CHUNK_BYTES: usize = 188 * 348;
/// Sanity cap for a single MKV SimpleBlock (16 MiB) so malformed files cannot OOM.
const MAX_BLOCK_BYTES: usize = 16 * 1024 * 1024;

pub type Bx = (u8, [u16; 4]);

#[derive(Debug, PartialEq)]
pub struct Marker {
    pub ms: i64,
    pub boxes: Vec<Bx>,
}

fn marker_boxes(sei: &[u8], scratch: &mut Vec<u8>) -> Option<Vec<Bx>> {
    // Fast-path reject: NAL type 6 (caller checked), SEI payloadType 5 (user_data_unregistered),
    // and enough bytes for type + size + 16-byte MARKER + 4-byte header.
    if sei.len() < 22 || sei[1] != 5 {
        return None;
    }
    scratch.clear();
    let mut zeros = 0u8;
    for &x in &sei[1..] {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue; // emulation prevention byte
        }
        zeros = if x == 0 { zeros.saturating_add(1) } else { 0 };
        scratch.push(x);
    }
    let p = match scratch.as_slice() {
        [5, _, rest @ ..] if rest.starts_with(MARKER) && rest.len() >= 20 => rest,
        _ => return None,
    };
    let u16_at = |i: usize| u16::from_be_bytes([p[i], p[i + 1]]);
    Some(
        (0..usize::from(p[17]))
            .map(|k| 20 + 9 * k)
            .take_while(|&i| i + 9 <= p.len())
            .map(|i| (p[i], [u16_at(i + 1), u16_at(i + 3), u16_at(i + 5), u16_at(i + 7)]))
            .collect(),
    )
}

#[inline]
fn maybe_push_nal(nal: &[u8], ms: i64, scratch: &mut Vec<u8>, out: &mut Vec<Marker>) {
    if nal.first().map(|h| h & 0x1F) == Some(6) {
        if let Some(boxes) = marker_boxes(nal, scratch) {
            out.push(Marker { ms, boxes });
        }
    }
}

/// Iterates Annex B NAL units in-place without allocating a Vec of slices.
fn for_each_annexb_nal(au: &[u8], mut f: impl FnMut(&[u8])) {
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if let Some(s) = start {
                let mut e = i;
                while e > s && au[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    f(&au[s..e]);
                }
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        let mut e = au.len();
        while e > s && au[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            f(&au[s..e]);
        }
    }
}

fn scan_ts_reader<R: Read>(mut reader: R) -> Vec<Marker> {
    let mut buf = vec![0u8; TS_CHUNK_BYTES];
    let mut filled = 0usize;
    let mut pid: Option<u16> = None;
    let mut out = Vec::new();
    let mut clock = Clock { first: None, last: 0 };
    let mut pes = Vec::with_capacity(64 * 1024);
    let mut pes_active = false;
    let mut scratch = Vec::with_capacity(256);

    let flush_pes = |pes: &[u8], clock: &mut Clock, scratch: &mut Vec<u8>, out: &mut Vec<Marker>| {
        if let Some((Some(pts), dts, body)) = parse_pes(pes) {
            clock.first.get_or_insert(dts.unwrap_or(pts));
            let ms = clock.ms(pts);
            for_each_annexb_nal(body, |nal| maybe_push_nal(nal, ms, scratch, out));
        }
    };

    loop {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
        let usable = (filled / 188) * 188;
        if usable == 0 {
            continue;
        }
        let chunk = &buf[..usable];
        if pid.is_none() {
            pid = pmt(chunk).and_then(|s| s.iter().find(|s| s.0 == H264).map(|s| s.1));
        }
        if let Some(video_pid) = pid {
            for p in chunk.chunks_exact(188) {
                if p[0] != 0x47 || (u16::from(p[1] & 0x1F) << 8 | u16::from(p[2])) != video_pid {
                    continue;
                }
                let Some(body) = payload(p) else { continue };
                if p[1] & 0x40 != 0 {
                    if pes_active {
                        flush_pes(&pes, &mut clock, &mut scratch, &mut out);
                    }
                    pes.clear();
                    pes_active = true;
                }
                if pes_active {
                    pes.extend_from_slice(body);
                }
            }
        }
        let rem = filled - usable;
        if rem > 0 {
            buf.copy_within(usable..filled, 0);
        }
        filled = rem;
    }
    if pes_active {
        flush_pes(&pes, &mut clock, &mut scratch, &mut out);
    }
    out
}

fn read_vint<R: Read>(r: &mut R, keep_marker: bool) -> Option<u64> {
    let mut first = [0u8; 1];
    r.read_exact(&mut first).ok()?;
    let len = first[0].leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mask = 0xFFu8.checked_shr(len as u32).unwrap_or(0);
    let mut v = u64::from(if keep_marker { first[0] } else { first[0] & mask });
    if len > 1 {
        let mut rest = [0u8; 7];
        r.read_exact(&mut rest[..len - 1]).ok()?;
        for &b in &rest[..len - 1] {
            v = (v << 8) | u64::from(b);
        }
    }
    Some(v)
}

fn scan_mkv_reader<R: Read + Seek>(r: R) -> Vec<Marker> {
    const SEGMENT: u32 = 0x1853_8067;
    const CLUSTER: u32 = 0x1F43_B675;
    const TIMECODE: u32 = 0xE7;
    const SIMPLE_BLOCK: u32 = 0xA3;

    let mut reader = BufReader::with_capacity(64 * 1024, r);
    let mut out = Vec::new();
    let mut cluster_ms = 0i64;
    let mut block = Vec::with_capacity(64 * 1024);
    let mut scratch = Vec::with_capacity(256);

    while let (Some(id), Some(size)) = (read_vint(&mut reader, true), read_vint(&mut reader, false)) {
        match id as u32 {
            SEGMENT | CLUSTER => continue, // step inside container
            TIMECODE if size <= 8 => {
                let mut tc = [0u8; 8];
                let n = size as usize;
                if reader.read_exact(&mut tc[..n]).is_err() {
                    break;
                }
                cluster_ms = tc[..n].iter().fold(0i64, |v, &x| (v << 8) | i64::from(x));
            }
            SIMPLE_BLOCK if size > 4 && (size as usize) <= MAX_BLOCK_BYTES => {
                let n = size as usize;
                block.resize(n, 0);
                if reader.read_exact(&mut block).is_err() {
                    break;
                }
                if block[0] == 0x81 {
                    let rel = i64::from(i16::from_be_bytes([block[1], block[2]]));
                    let ms = cluster_ms + rel;
                    let mut data = &block[4..];
                    while data.len() >= 4 {
                        let nal_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
                        let Some(end) = 4usize.checked_add(nal_len) else { break };
                        let Some(unit) = data.get(4..end) else { break };
                        maybe_push_nal(unit, ms, &mut scratch, &mut out);
                        data = &data[end..];
                    }
                }
            }
            _ => {
                let Ok(skip) = i64::try_from(size) else { break };
                if reader.seek_relative(skip).is_err() {
                    break;
                }
            }
        }
    }
    out
}

/// Every marker in a clip in time order. Streams from disk in O(1) RAM.
pub fn scan(path: &Path) -> Vec<Marker> {
    let Ok(file) = File::open(path) else { return Vec::new() };
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let mut m = if ext.as_deref() == Some("mkv") {
        scan_mkv_reader(file)
    } else {
        scan_ts_reader(file)
    };
    m.sort_by_key(|m| m.ms);
    m
}

/// "type:from-to,..." in ms, duplicate detections of a type merged into one
pub fn spans(markers: &[Marker]) -> String {
    let mut hits: Vec<(u8, i64)> = markers.iter().flat_map(|m| m.boxes.iter().map(|b| (b.0, m.ms))).collect();
    hits.sort_unstable();
    hits.dedup();
    let mut merged: Vec<(u8, i64, i64)> = Vec::new();
    for (t, ms) in hits {
        match merged.last_mut() {
            Some(s) if s.0 == t && ms - s.2 <= SPAN_GAP_MS => s.2 = ms,
            _ => merged.push((t, ms, ms)),
        }
    }
    let mut out = String::with_capacity(merged.len() * 16);
    for (idx, (t, a, b)) in merged.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{t}:{a}-{b}");
    }
    out
}

fn ass_time(ms: i64) -> String {
    let cs = ms.max(0) / 10;
    format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

/// Advanced SubStation Alpha "subtitles" as a box drawing mechanism because mpv supports it
pub fn ass(markers: &[Marker], w: u32, h: u32, style: impl Fn(u8) -> Option<(String, String)>) -> String {
    let font = (h / 28).max(10);
    let bord = (h / 270).max(2);
    let font_face = if cfg!(target_os = "windows") {
        "Segoe UI"
    } else if cfg!(target_os = "macos") {
        "Helvetica Neue"
    } else {
        "sans-serif"
    };
    let mut s = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 2\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, \
         Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, \
         MarginL, MarginR, MarginV, Encoding\n\
         Style: Box,{font_face},{font},&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,{bord},0,7,0,0,0,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    );
    // combine if needed
    let mut open: Vec<(Bx, i64, i64)> = Vec::new();
    let mut lines: Vec<(Bx, i64, i64)> = Vec::new();
    for (k, m) in markers.iter().enumerate() {
        let until = markers.get(k + 1).map_or(m.ms + BOX_HOLD_MS, |n| n.ms.min(m.ms + BOX_HOLD_MS));
        let mut next = Vec::with_capacity(m.boxes.len());
        for &b in &m.boxes {
            match open.iter().position(|o| o.0 == b && o.2 == m.ms) {
                Some(j) => next.push((b, open.swap_remove(j).1, until)),
                None => next.push((b, m.ms, until)),
            }
        }
        lines.append(&mut open);
        open = next;
    }
    lines.append(&mut open);
    let (sx, sy) = (f64::from(w) / 10_000.0, f64::from(h) / 10_000.0);
    for ((t, [x1, y1, x2, y2]), from, to) in lines {
        let Some((label, color)) = style(t) else { continue };
        let x = |v: u16| (f64::from(v.min(10_000)) * sx).round() as i64;
        let y = |v: u16| (f64::from(v.min(10_000)) * sy).round() as i64;
        let (l, r, top, bot) = (x(x1.min(x2)), x(x1.max(x2)), y(y1.min(y2)), y(y1.max(y2)));
        let (a, b) = (ass_time(from), ass_time(to));
        let _ = writeln!(
            s,
            "Dialogue: 0,{a},{b},Box,,0,0,0,,{{\\pos(0,0)\\an7\\p1\\1a&HFF&\\3c{color}}}m {l} {top} l {r} {top} l {r} {bot} l {l} {bot}{{\\p0}}"
        );
        let _ = writeln!(s, "Dialogue: 1,{a},{b},Box,,0,0,0,,{{\\pos({l},{top})\\an1\\1c{color}}}{label}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sei(boxes: &[u8], count: u8) -> Vec<u8> {
        let mut s = vec![0x06, 5, 0];
        s.extend_from_slice(MARKER);
        s.extend_from_slice(&[1, count, 0xFF, 0xFF]);
        s.extend_from_slice(boxes);
        s.push(0);
        s
    }

    #[test]
    fn reads_marker_boxes() {
        let mut scratch = Vec::new();
        let s = sei(&[1, 0x18, 0xA8, 8, 0x76, 0x21, 0x72, 0x1F, 0xE6, 4, 0x16, 0x36, 0, 0, 3, 0, 0x1E, 0x31], 2);
        assert_eq!(marker_boxes(&s, &mut scratch), Some(vec![(1, [6312, 2166, 8562, 8166]), (4, [5686, 0, 30, 12544])]));
        assert_eq!(marker_boxes(&sei(&[], 0), &mut scratch), Some(vec![]));
        assert_eq!(marker_boxes(&[0x06, 5, 16, 0, 0], &mut scratch), None);
        assert_eq!(marker_boxes(&[0x06, 1, 0, 0, 0], &mut scratch), None);
    }

    #[test]
    fn spans_merge_nearby_detections() {
        let m = |ms, t| Marker { ms, boxes: vec![(t, [0; 4])] };
        let markers = [m(0, 4), m(50, 6), m(900, 4), m(2500, 4), m(3000, 4)];
        assert_eq!(spans(&markers), "4:0-900,4:2500-3000,6:50-50");
    }

    #[test]
    fn ass_joins_a_steady_box() {
        let b = (4, [0, 0, 5000, 5000]);
        let markers = [Marker { ms: 0, boxes: vec![b] }, Marker { ms: 80, boxes: vec![b] }, Marker { ms: 160, boxes: vec![] }];
        let s = ass(&markers, 1000, 500, |_| Some(("Person".into(), "&H00FF00&".into())));
        assert_eq!(s.matches("Dialogue: 0,0:00:00.00,0:00:00.16").count(), 1, "{s}");
        assert!(s.contains("m 0 0 l 500 0 l 500 250 l 0 250"));
    }

    #[test]
    fn streams_mkv_simple_block() {
        let nal = sei(&[4, 0, 100, 0, 200, 0x13, 0x88, 0x13, 0x88], 1);
        let mut block = vec![0x81, 0x00, 0x32, 0x00]; // track 1, +50ms, flags 0
        block.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        block.extend_from_slice(&nal);

        let mut mkv = Vec::new();
        // Segment (unknown size 0x01FFFFFFFFFFFFFF)
        mkv.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        // Void element to skip (id 0xEC, size 3)
        mkv.extend_from_slice(&[0xEC, 0x83, 0xAA, 0xBB, 0xCC]);
        // Cluster (unknown size)
        mkv.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        // Timecode = 1000ms (0x03E8)
        mkv.extend_from_slice(&[0xE7, 0x82, 0x03, 0xE8]);
        // SimpleBlock
        mkv.push(0xA3);
        mkv.push(0x80 | (block.len() as u8));
        mkv.extend_from_slice(&block);

        let markers = scan_mkv_reader(Cursor::new(mkv));
        assert_eq!(markers, vec![Marker { ms: 1050, boxes: vec![(4, [100, 200, 5000, 5000])] }]);
    }

    /// `TAPFEED_CLIP=<a .ts or .mkv> cargo test -- --ignored scan_real_clip --nocapture`
    #[test]
    #[ignore]
    fn scan_real_clip() {
        let src = std::env::var("TAPFEED_CLIP").expect("set TAPFEED_CLIP");
        let t = std::time::Instant::now();
        let m = scan(Path::new(&src));
        println!("{} markers in {:?}\n{}", m.len(), t.elapsed(), spans(&m));
    }
}
