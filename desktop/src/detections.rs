//! Detection boxes as the Tapo app draws them - H.264 SEI tagged as "TPLINKMARKERBOX."
//! Types are borrowed from TapoNVR project: https://github.com/loorisr/TapoNVR/blob/main/src/detection_rtsp.go

use std::fmt::Write as _;
use std::path::Path;

use crate::remux::{nals, parse_pes, payload, pmt, Clock, H264};

const MARKER: &[u8] = b"TPLINKMARKERBOX.";
const SPAN_GAP_MS: i64 = 1_000;
const BOX_HOLD_MS: i64 = 500;

pub type Bx = (u8, [u16; 4]);

#[derive(Debug, PartialEq)]
pub struct Marker {
    pub ms: i64,
    pub boxes: Vec<Bx>,
}

fn marker_boxes(sei: &[u8]) -> Option<Vec<Bx>> {
    let mut b = Vec::with_capacity(sei.len());
    let mut zeros = 0;
    for &x in sei.iter().skip(1) {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue; // emulation prevention byte
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        b.push(x);
    }
    let p = match b.as_slice() {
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

fn push_markers<'a>(units: impl Iterator<Item = &'a [u8]>, ms: i64, out: &mut Vec<Marker>) {
    for n in units {
        if n.first().map(|h| h & 0x1F) == Some(6) {
            if let Some(boxes) = marker_boxes(n) {
                out.push(Marker { ms, boxes });
            }
        }
    }
}

fn scan_ts(data: &[u8]) -> Vec<Marker> {
    let Some(pid) = pmt(data).and_then(|s| s.iter().find(|s| s.0 == H264).map(|s| s.1)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut clock = Clock { first: None, last: 0 };
    let mut pes: Option<Vec<u8>> = None;
    let mut take = |buf: &[u8], out: &mut Vec<Marker>| {
        if let Some((Some(pts), dts, body)) = parse_pes(buf) {
            clock.first.get_or_insert(dts.unwrap_or(pts));
            push_markers(nals(body).into_iter(), clock.ms(pts), out);
        }
    };
    for p in data.chunks_exact(188) {
        if p[0] != 0x47 || (u16::from(p[1] & 0x1F) << 8 | u16::from(p[2])) != pid {
            continue;
        }
        let Some(body) = payload(p) else { continue };
        if p[1] & 0x40 != 0 {
            if let Some(buf) = pes.take() {
                take(&buf, &mut out);
            }
            pes = Some(Vec::with_capacity(64 * 1024));
        }
        if let Some(buf) = pes.as_mut() {
            buf.extend_from_slice(body);
        }
    }
    out
}

fn ebml_head(b: &[u8], i: &mut usize) -> Option<(u32, u64)> {
    let vint = |i: &mut usize, keep_marker: bool| -> Option<u64> {
        let first = *b.get(*i)?;
        let len = first.leading_zeros() as usize + 1;
        if len > 8 || *i + len > b.len() {
            return None;
        }
        let mut v = u64::from(if keep_marker { first } else { first & (0xFF >> len) });
        for k in 1..len {
            v = v << 8 | u64::from(b[*i + k]);
        }
        *i += len;
        Some(v)
    };
    let id = vint(i, true)? as u32;
    Some((id, vint(i, false)?))
}

fn scan_mkv(b: &[u8]) -> Vec<Marker> {
    const SEGMENT: u32 = 0x1853_8067;
    const CLUSTER: u32 = 0x1F43_B675;
    const TIMECODE: u32 = 0xE7;
    const SIMPLE_BLOCK: u32 = 0xA3;
    let mut out = Vec::new();
    let mut cluster_ms = 0i64;
    let mut i = 0;
    while let Some((id, size)) = ebml_head(b, &mut i) {
        let end = i.saturating_add(size as usize).min(b.len());
        match id {
            SEGMENT | CLUSTER => continue, // step inside
            TIMECODE => cluster_ms = b[i..end].iter().fold(0i64, |v, &x| v << 8 | i64::from(x)),
            SIMPLE_BLOCK if end - i > 4 && b[i] == 0x81 => {
                let rel = i64::from(i16::from_be_bytes([b[i + 1], b[i + 2]]));
                let mut data = &b[i + 4..end];
                let mut units = Vec::new();
                while data.len() >= 4 {
                    let n = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
                    let Some(unit) = data.get(4..4 + n) else { break };
                    units.push(unit);
                    data = &data[4 + n..];
                }
                push_markers(units.into_iter(), cluster_ms + rel, &mut out);
            }
            _ => {}
        }
        i = end;
    }
    out
}

/// Every marker in a clip in time order
pub fn scan(path: &Path) -> Vec<Marker> {
    let Ok(data) = std::fs::read(path) else { return Vec::new() };
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let mut m = if ext.as_deref() == Some("mkv") { scan_mkv(&data) } else { scan_ts(&data) };
    m.sort_by_key(|m| m.ms);
    m
}

/// "type:from-to,..." in ms, duplicate detections of a type merged into one
pub fn spans(markers: &[Marker]) -> String {
    let mut hits: Vec<(u8, i64)> = markers.iter().flat_map(|m| m.boxes.iter().map(|b| (b.0, m.ms))).collect();
    hits.sort_unstable();
    hits.dedup();
    let mut spans: Vec<(u8, i64, i64)> = Vec::new();
    for (t, ms) in hits {
        match spans.last_mut() {
            Some(s) if s.0 == t && ms - s.2 <= SPAN_GAP_MS => s.2 = ms,
            _ => spans.push((t, ms, ms)),
        }
    }
    spans.iter().map(|(t, a, b)| format!("{t}:{a}-{b}")).collect::<Vec<_>>().join(",")
}

fn ass_time(ms: i64) -> String {
    let cs = ms.max(0) / 10;
    format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

/// Advanced SubStation Alpha "subtitles" as a box drawing mechanism because mpv supports it
pub fn ass(markers: &[Marker], w: u32, h: u32, style: impl Fn(u8) -> Option<(String, String)>) -> String {
    let font = (h / 28).max(10);
    let bord = (h / 270).max(2);
    let mut s = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 2\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, \
         Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, \
         MarginL, MarginR, MarginV, Encoding\n\
         Style: Box,Segoe UI,{font},&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,{bord},0,7,0,0,0,1\n\n\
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
        let s = sei(&[1, 0x18, 0xA8, 8, 0x76, 0x21, 0x72, 0x1F, 0xE6, 4, 0x16, 0x36, 0, 0, 3, 0, 0x1E, 0x31], 2);
        assert_eq!(marker_boxes(&s), Some(vec![(1, [6312, 2166, 8562, 8166]), (4, [5686, 0, 30, 12544])]));
        assert_eq!(marker_boxes(&sei(&[], 0)), Some(vec![]));
        assert_eq!(marker_boxes(&[0x06, 5, 16, 0, 0]), None);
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
