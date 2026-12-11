//! Native MPEG-TS -> MP4 remuxer, no ffmpeg required.
//!
//! Parses the TS container (PAT/PMT), reassembles PES packets, then:
//! - video: Annex-B H.264 NAL units are converted to length-prefixed
//!   samples, SPS/PPS are moved into the avcC box (parsed for dimensions)
//! - audio: ADTS frames become raw AAC samples with an esds descriptor
//!
//! The MP4 is written faststart-style (ftyp | moov | mdat): sample chunk
//! offsets are computed before writing because every box size is known
//! up front. Supported input: H.264 video + AAC audio in MPEG-TS, which
//! is the common case for HLS sources. Anything else errors out so callers can
//! fall back to keeping the .ts file (or to ffmpeg when available).

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct MuxStats {
    pub video_samples: usize,
    pub audio_samples: usize,
    pub width: u32,
    pub height: u32,
    pub audio_sample_rate: u32,
}

// ---------------------------------------------------------------------------
// TS reading
// ---------------------------------------------------------------------------

struct TsReader<R: Read> {
    reader: R,
    prefix: usize, // bytes skipped before each sync byte (0 for 188, 4 for 192)
    buf: Vec<u8>,
}

impl<R: Read> TsReader<R> {
    fn next_packet(&mut self) -> Option<(u16, bool, Vec<u8>)> {
        if self.reader.read_exact(&mut self.buf).is_err() {
            return None;
        }
        let p = &self.buf;
        let base = self.prefix;
        if p[base] != 0x47 {
            return None;
        }
        let pusi = p[base + 1] & 0x40 != 0;
        let pid = (((p[base + 1] & 0x1F) as u16) << 8) | p[base + 2] as u16;
        let afc = (p[base + 3] >> 4) & 0x3;
        if afc == 0 || afc == 2 {
            return Some((pid, pusi, Vec::new()));
        }
        let payload_start = if afc == 3 {
            base + 5 + p[base + 4] as usize
        } else {
            base + 4
        };
        if payload_start >= p.len() {
            return Some((pid, pusi, Vec::new()));
        }
        Some((pid, pusi, p[payload_start..].to_vec()))
    }
}

fn open_ts(path: &Path) -> Result<TsReader<BufReader<File>>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, f);
    let mut head = [0u8; 8];
    use std::io::Seek;
    reader
        .read_exact(&mut head)
        .context("file too small to be MPEG-TS")?;
    reader.seek(std::io::SeekFrom::Start(0))?;
    let (packet_size, prefix) = if head[0] == 0x47 {
        (188usize, 0usize)
    } else if head.len() >= 5 && head[4] == 0x47 {
        (192usize, 4usize)
    } else {
        bail!("input does not start with the TS sync byte");
    };
    Ok(TsReader {
        reader,
        prefix,
        buf: vec![0u8; packet_size],
    })
}

fn parse_pat(payload: &[u8]) -> Option<u16> {
    let ptr = *payload.first()? as usize;
    let sec = payload.get(1 + ptr..)?;
    if sec.first() != Some(&0) {
        return None;
    }
    let seclen = (((sec.get(1)? & 0xF) as usize) << 8) | *sec.get(2)? as usize;
    let end = (3 + seclen).min(sec.len());
    let mut j = 8; // first entry starts at section byte 8
    while j + 4 <= end {
        let program = ((sec[j] as u16) << 8) | sec[j + 1] as u16;
        let pid = (((sec[j + 2] & 0x1F) as u16) << 8) | sec[j + 3] as u16;
        if program != 0 {
            return Some(pid);
        }
        j += 4;
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct EsInfo {
    pid: u16,
    stream_type: u8,
}

fn parse_pmt(payload: &[u8]) -> Option<Vec<EsInfo>> {
    let ptr = *payload.first()? as usize;
    let sec = payload.get(1 + ptr..)?;
    if sec.first() != Some(&2) {
        return None;
    }
    let seclen = (((sec.get(1)? & 0xF) as usize) << 8) | *sec.get(2)? as usize;
    let end = (3 + seclen).saturating_sub(4).min(sec.len());
    let pil = (((*sec.get(10)? & 0xF) as usize) << 8) | *sec.get(11)? as usize;
    let mut j = 12 + pil;
    let mut out = Vec::new();
    while j + 5 <= end {
        let stream_type = sec[j];
        let pid = (((sec[j + 1] & 0x1F) as u16) << 8) | sec[j + 2] as u16;
        let eil = (((sec[j + 3] & 0xF) as usize) << 8) | sec[j + 4] as usize;
        out.push(EsInfo { pid, stream_type });
        j += 5 + eil;
    }
    Some(out)
}

/// First pass: find PAT/PMT and the elementary streams.
fn probe_streams(path: &Path) -> Result<Vec<EsInfo>> {
    let mut ts = open_ts(path)?;
    let mut pmt_pid: Option<u16> = None;
    // PMT is repeated frequently; scanning a few MB is more than enough.
    for _ in 0..50_000 {
        let Some((pid, pusi, payload)) = ts.next_packet() else {
            break;
        };
        if payload.is_empty() {
            continue;
        }
        if pid == 0 && pusi && pmt_pid.is_none() {
            pmt_pid = parse_pat(&payload);
            continue;
        }
        if Some(pid) == pmt_pid && pusi {
            if let Some(streams) = parse_pmt(&payload) {
                if !streams.is_empty() {
                    return Ok(streams);
                }
            }
        }
    }
    bail!("no PMT found - not a valid MPEG-TS program")
}

// ---------------------------------------------------------------------------
// PES handling
// ---------------------------------------------------------------------------

fn parse_pes(data: &[u8]) -> Result<(u8, Option<i64>, Option<i64>, &[u8])> {
    if data.len() < 9 || &data[0..3] != b"\x00\x00\x01" {
        bail!("PES packet without start code");
    }
    let sid = data[3];
    // Some stream ids have no optional PES header fields.
    if matches!(sid, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xFF) {
        return Ok((sid, None, None, &data[6..]));
    }
    let flags = data[7];
    let pts_dts = flags >> 6;
    let hlen = data[8] as usize;
    let header_end = 9 + hlen;
    if header_end > data.len() {
        bail!("truncated PES header");
    }
    fn decode_ts(b: &[u8]) -> i64 {
        let p0 = (((b[0] >> 1) & 0x07) as i64) << 30;
        let p1 = (b[1] as i64) << 22;
        let p2 = (((b[2] >> 1) & 0x7F) as i64) << 15;
        let p3 = (b[3] as i64) << 7;
        let p4 = ((b[4] >> 1) & 0x7F) as i64;
        p0 | p1 | p2 | p3 | p4
    }
    let mut pts = None;
    let mut dts = None;
    if pts_dts == 1 || pts_dts == 3 {
        if data.len() < 14 {
            bail!("truncated PTS");
        }
        pts = Some(decode_ts(&data[9..14]));
    }
    if pts_dts == 3 {
        if data.len() < 19 {
            bail!("truncated DTS");
        }
        dts = Some(decode_ts(&data[14..19]));
    }
    if dts.is_none() {
        dts = pts;
    }
    Ok((sid, pts, dts, &data[header_end..]))
}

struct PesBuf {
    pts: Option<i64>,
    dts: Option<i64>,
    data: Vec<u8>,
}

#[derive(Debug, Clone)]
struct VideoSample {
    pts: i64,
    dts: i64,
    size: u32,
    key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AudioParams {
    object_type: u8,
    sample_rate_index: u8,
    sample_rate: u32,
    channels: u8,
}

struct MuxState {
    video_writer: BufWriter<File>,
    audio_writer: BufWriter<File>,
    video: Vec<VideoSample>,
    audio_sizes: Vec<u32>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    audio_params: Option<AudioParams>,
    audio_first_pts90: Option<i64>,
}

fn split_nals(data: &[u8]) -> Vec<(usize, usize, u8)> {
    // Returns (header_offset, end_offset, nal_type).
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (header_pos, start_code_pos)
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let sc_pos = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            let hdr = sc_pos + if i > 0 && data[i - 1] == 0 { 4 } else { 3 };
            if hdr < data.len() {
                starts.push((hdr, sc_pos));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, (hdr, _)) in starts.iter().enumerate() {
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].1
        } else {
            data.len()
        };
        if end > *hdr {
            out.push((*hdr, end, data[*hdr] & 0x1F));
        }
    }
    out
}

fn handle_video_pes(payload: &[u8], pts: i64, dts: i64, st: &mut MuxState) -> Result<()> {
    let mut sample: Vec<u8> = Vec::new();
    let mut key = false;
    for (hdr, end, ntype) in split_nals(payload) {
        let nal = &payload[hdr..end];
        match ntype {
            7 => match &st.sps {
                None => st.sps = Some(nal.to_vec()),
                Some(existing) if existing.as_slice() == nal => {}
                Some(_) => bail!("changing SPS mid-stream unsupported by native muxer"),
            },
            8 => match &st.pps {
                None => st.pps = Some(nal.to_vec()),
                Some(existing) if existing.as_slice() == nal => {}
                Some(_) => bail!("changing PPS mid-stream unsupported by native muxer"),
            },
            9 => {} // AUD: dropped, samples are length-prefixed in MP4
            _ => {
                if ntype == 5 {
                    key = true;
                }
                sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                sample.extend_from_slice(nal);
            }
        }
    }
    if sample.is_empty() {
        return Ok(());
    }
    st.video_writer
        .write_all(&sample)
        .context("writing video sample data")?;
    st.video.push(VideoSample {
        pts,
        dts,
        size: sample.len() as u32,
        key,
    });
    Ok(())
}

fn parse_adts_header(d: &[u8]) -> Result<(AudioParams, usize, usize)> {
    // Returns (params, header_len, frame_len).
    if d.len() < 7 {
        bail!("truncated ADTS header");
    }
    if d[0] != 0xFF || (d[1] & 0xF0) != 0xF0 {
        bail!("invalid ADTS sync");
    }
    let protection_absent = d[1] & 1 == 1;
    let header_len = if protection_absent { 7 } else { 9 };
    let profile = d[2] >> 6;
    let sr_index = (d[2] >> 2) & 0xF;
    let channels = ((d[2] & 1) << 2) | (d[3] >> 6);
    let frame_len =
        (((d[3] & 0x03) as usize) << 11) | ((d[4] as usize) << 3) | ((d[5] as usize) >> 5);
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    if sr_index as usize >= RATES.len() {
        bail!("unsupported ADTS sampling frequency index {sr_index}");
    }
    Ok((
        AudioParams {
            object_type: profile + 1,
            sample_rate_index: sr_index,
            sample_rate: RATES[sr_index as usize],
            channels,
        },
        header_len,
        frame_len,
    ))
}

fn handle_audio_pes(payload: &[u8], pts90: Option<i64>, st: &mut MuxState) -> Result<()> {
    if st.audio_first_pts90.is_none() {
        st.audio_first_pts90 = pts90;
    }
    let mut off = 0usize;
    while off < payload.len() {
        let (params, header_len, frame_len) = parse_adts_header(&payload[off..])?;
        if frame_len < header_len || off + frame_len > payload.len() {
            bail!("truncated ADTS frame");
        }
        match st.audio_params {
            None => st.audio_params = Some(params),
            Some(p) if p != params => {
                bail!("changing AAC parameters mid-stream unsupported by native muxer")
            }
            _ => {}
        }
        let body = &payload[off + header_len..off + frame_len];
        st.audio_writer
            .write_all(body)
            .context("writing audio sample data")?;
        st.audio_sizes.push(body.len() as u32);
        off += frame_len;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SPS parsing (dimensions for avc1)
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn bit(&mut self) -> Result<u32> {
        let byte = *self
            .data
            .get(self.pos >> 3)
            .context("SPS bitstream overrun")?;
        let v = ((byte >> (7 - (self.pos & 7))) & 1) as u32;
        self.pos += 1;
        Ok(v)
    }
    fn bits(&mut self, n: usize) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }
    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0usize;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                bail!("invalid Exp-Golomb code in SPS");
            }
        }
        if zeros == 0 {
            Ok(0)
        } else {
            Ok((1 << zeros) - 1 + self.bits(zeros)?)
        }
    }
    fn se(&mut self) -> Result<i32> {
        let k = self.ue()? as i32;
        if k % 2 == 1 {
            Ok((k + 1) / 2)
        } else {
            Ok(-(k / 2))
        }
    }
}

/// Parse (width, height) from an SPS NAL unit (including the nal header byte).
fn parse_sps_dimensions(sps_nal: &[u8]) -> Result<(u32, u32)> {
    if sps_nal.len() < 4 {
        bail!("SPS too short");
    }
    // Strip emulation prevention bytes (00 00 03 -> 00 00), skip header byte.
    let mut rbsp = Vec::with_capacity(sps_nal.len());
    let mut i = 1;
    while i < sps_nal.len() {
        if i + 2 < sps_nal.len() && sps_nal[i] == 0 && sps_nal[i + 1] == 0 && sps_nal[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(sps_nal[i]);
            i += 1;
        }
    }
    let mut br = BitReader {
        data: &rbsp,
        pos: 0,
    };
    let profile = br.bits(8)?;
    let _constraint = br.bits(8)?;
    let _level = br.bits(8)?;
    let _sps_id = br.ue()?;
    let mut chroma_format = 1u32; // 4:2:0 default for non-high profiles
    if matches!(profile, 100 | 110 | 118 | 122 | 128 | 138 | 139 | 134 | 135) {
        chroma_format = br.ue()?;
        if chroma_format == 3 {
            br.bit()?; // separate_colour_plane_flag
        }
        br.ue()?; // bit_depth_luma_minus8
        br.ue()?; // bit_depth_chroma_minus8
        br.bit()?; // qpprime_y_zero_transform_bypass_flag
        if br.bit()? == 1 {
            bail!("SPS scaling matrices unsupported by native muxer");
        }
    }
    br.ue()?; // log2_max_frame_num_minus4
    let poc_type = br.ue()?;
    if poc_type == 0 {
        br.ue()?;
    } else if poc_type == 1 {
        br.bit()?;
        br.se()?;
        br.se()?;
        let n = br.ue()?;
        for _ in 0..n {
            br.se()?;
        }
    } else if poc_type != 2 {
        bail!("unknown pic_order_cnt_type {poc_type}");
    }
    br.ue()?; // max_num_ref_frames
    br.bit()?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = br.ue()? as i64;
    let h_map = br.ue()? as i64;
    let frame_mbs_only = br.bit()? as i64;
    if frame_mbs_only == 0 {
        br.bit()?; // mb_adaptive_frame_field_flag
    }
    br.bit()?; // direct_8x8_inference_flag
    let (mut cl, mut cr, mut ct, mut cb) = (0i64, 0i64, 0i64, 0i64);
    if br.bit()? == 1 {
        cl = br.ue()? as i64;
        cr = br.ue()? as i64;
        ct = br.ue()? as i64;
        cb = br.ue()? as i64;
    }
    let (sub_w, sub_h) = match chroma_format {
        1 => (2i64, 2i64),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_unit_x = sub_w;
    let crop_unit_y = sub_h * (2 - frame_mbs_only);
    let width = (w_mbs + 1) * 16 - (cl + cr) * crop_unit_x;
    let height = (2 - frame_mbs_only) * (h_map + 1) * 16 - (ct + cb) * crop_unit_y;
    if width <= 0 || height <= 0 {
        bail!("invalid SPS dimensions {width}x{height}");
    }
    Ok((width as u32, height as u32))
}

// ---------------------------------------------------------------------------
// MP4 box writing
// ---------------------------------------------------------------------------

fn push_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn push_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + payload.len());
    p.push(version);
    p.extend_from_slice(&flags.to_be_bytes()[1..]);
    p.extend_from_slice(payload);
    bx(kind, &p)
}
fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    push_u32(&mut out, (payload.len() + 8) as u32);
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn rle_deltas(deltas: &[u64]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for d in deltas {
        let d = *d as u32;
        match out.last_mut() {
            Some((count, last)) if *last == d => *count += 1,
            _ => out.push((1, d)),
        }
    }
    out
}

fn rle_offsets(offsets: &[i64]) -> Vec<(u32, i32)> {
    let mut out: Vec<(u32, i32)> = Vec::new();
    for o in offsets {
        let o = *o as i32;
        match out.last_mut() {
            Some((count, last)) if *last == o => *count += 1,
            _ => out.push((1, o)),
        }
    }
    out
}

fn ms_duration(duration_media: u64, timescale: u32) -> u32 {
    let ms = (duration_media as u128 * 1000 + (timescale / 2) as u128) / timescale as u128;
    ms.min(u32::MAX as u128) as u32
}

#[allow(clippy::too_many_arguments)]
fn build_trak(
    is_video: bool,
    track_id: u32,
    timescale: u32,
    media_duration: u64,
    first_pts_media: i64,
    presentation_duration_media: u64,
    sizes: &[u32],
    durations: &[u64],
    keyframes: &[u32],
    ctts: Option<&[i64]>,
    chunk_offset: u32,
    width: u32,
    height: u32,
    sample_entry: &[u8],
) -> Result<Vec<u8>> {
    let tkhd_duration = ms_duration(presentation_duration_media, timescale);

    // tkhd
    let mut tkhd = Vec::new();
    push_u32(&mut tkhd, 0); // creation
    push_u32(&mut tkhd, 0); // modification
    push_u32(&mut tkhd, track_id);
    push_u32(&mut tkhd, 0); // reserved
    push_u32(&mut tkhd, tkhd_duration);
    tkhd.extend_from_slice(&[0u8; 8]); // reserved
    push_u16(&mut tkhd, 0); // layer
    push_u16(&mut tkhd, if is_video { 0 } else { 1 }); // alternate_group
    push_u16(&mut tkhd, if is_video { 0 } else { 0x0100 }); // volume
    push_u16(&mut tkhd, 0); // reserved
    for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        push_u32(&mut tkhd, m);
    }
    push_u32(&mut tkhd, if is_video { width << 16 } else { 0 });
    push_u32(&mut tkhd, if is_video { height << 16 } else { 0 });
    let tkhd_box = full_box(b"tkhd", 0, 0x7, &tkhd);

    // edts/elst when the track's first presented sample is offset in time
    let edts_box = if first_pts_media > 0 {
        let mut elst = Vec::new();
        push_u32(&mut elst, 1);
        push_u32(&mut elst, tkhd_duration);
        push_u32(&mut elst, first_pts_media as u32);
        push_u16(&mut elst, 1); // media_rate_integer
        push_u16(&mut elst, 0);
        Some(bx(b"edts", &full_box(b"elst", 0, 0, &elst)))
    } else {
        None
    };

    // mdhd
    let mut mdhd = Vec::new();
    push_u32(&mut mdhd, 0);
    push_u32(&mut mdhd, 0);
    push_u32(&mut mdhd, timescale);
    if media_duration > u32::MAX as u64 {
        bail!("media duration too large for version-0 mdhd");
    }
    push_u32(&mut mdhd, media_duration as u32);
    push_u16(&mut mdhd, 0x55C4); // 'und' language (packed) - actually 0x55c4 = 'und'
    push_u16(&mut mdhd, 0);
    let mdhd_box = full_box(b"mdhd", 0, 0, &mdhd);

    // hdlr
    let mut hdlr = Vec::new();
    push_u32(&mut hdlr, 0);
    hdlr.extend_from_slice(if is_video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(if is_video {
        b"VideoHandler\x00"
    } else {
        b"SoundHandler\x00"
    });
    let hdlr_box = full_box(b"hdlr", 0, 0, &hdlr);

    // stbl
    let mut stsd_payload = Vec::new();
    push_u32(&mut stsd_payload, 1);
    stsd_payload.extend_from_slice(sample_entry);
    let stsd = full_box(b"stsd", 0, 0, &stsd_payload);

    let stts_entries = rle_deltas(durations);
    let mut stts_payload = Vec::new();
    push_u32(&mut stts_payload, stts_entries.len() as u32);
    for (count, delta) in &stts_entries {
        push_u32(&mut stts_payload, *count);
        push_u32(&mut stts_payload, *delta);
    }
    let stts = full_box(b"stts", 0, 0, &stts_payload);

    let mut stbl_inner = stsd;
    stbl_inner.extend_from_slice(&stts);

    if !keyframes.is_empty() && (keyframes.len() as u64) < sizes.len() as u64 {
        let mut p = Vec::new();
        push_u32(&mut p, keyframes.len() as u32);
        for k in keyframes {
            push_u32(&mut p, *k);
        }
        stbl_inner.extend_from_slice(&full_box(b"stss", 0, 0, &p));
    }

    if let Some(offsets) = ctts {
        if offsets.iter().any(|o| *o != 0) {
            let entries = rle_offsets(offsets);
            let mut p = Vec::new();
            push_u32(&mut p, entries.len() as u32);
            for (count, off) in &entries {
                push_u32(&mut p, *count);
                push_u32(&mut p, *off as u32);
            }
            stbl_inner.extend_from_slice(&full_box(b"ctts", 1, 0, &p));
        }
    }

    // stsc: single chunk holding every sample
    let mut stsc_payload = Vec::new();
    push_u32(&mut stsc_payload, 1);
    push_u32(&mut stsc_payload, 1);
    push_u32(&mut stsc_payload, sizes.len() as u32);
    push_u32(&mut stsc_payload, 1);
    stbl_inner.extend_from_slice(&full_box(b"stsc", 0, 0, &stsc_payload));

    let mut stsz_payload = Vec::new();
    push_u32(&mut stsz_payload, 0);
    push_u32(&mut stsz_payload, sizes.len() as u32);
    for s in sizes {
        push_u32(&mut stsz_payload, *s);
    }
    stbl_inner.extend_from_slice(&full_box(b"stsz", 0, 0, &stsz_payload));

    let mut stco_payload = Vec::new();
    push_u32(&mut stco_payload, 1);
    push_u32(&mut stco_payload, chunk_offset);
    stbl_inner.extend_from_slice(&full_box(b"stco", 0, 0, &stco_payload));

    let stbl = bx(b"stbl", &stbl_inner);

    // minf
    let media_header = if is_video {
        let mut p = Vec::new();
        push_u16(&mut p, 0); // graphicsmode
        push_u16(&mut p, 0);
        push_u16(&mut p, 0);
        push_u16(&mut p, 0);
        full_box(b"vmhd", 0, 1, &p)
    } else {
        let mut p = Vec::new();
        push_u16(&mut p, 0); // balance
        push_u16(&mut p, 0);
        full_box(b"smhd", 0, 0, &p)
    };
    let dinf = build_dinf();
    let mut minf_inner = media_header;
    minf_inner.extend_from_slice(&dinf);
    minf_inner.extend_from_slice(&stbl);
    let minf = bx(b"minf", &minf_inner);

    let mut mdia_inner = mdhd_box;
    mdia_inner.extend_from_slice(&hdlr_box);
    mdia_inner.extend_from_slice(&minf);
    let mdia = bx(b"mdia", &mdia_inner);

    let mut trak_inner = tkhd_box;
    if let Some(edts) = edts_box {
        trak_inner.extend_from_slice(&edts);
    }
    trak_inner.extend_from_slice(&mdia);
    Ok(bx(b"trak", &trak_inner))
}

fn build_avc_sample_entry(sps: &[u8], pps: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() {
        bail!("missing SPS/PPS for avcC");
    }
    let mut avcc = Vec::new();
    avcc.push(1u8); // configurationVersion
    avcc.push(sps[1]); // AVCProfileIndication
    avcc.push(sps[2]); // profile_compatibility
    avcc.push(sps[3]); // AVCLevelIndication
    avcc.push(0xFF); // 6 bits reserved + lengthSizeMinusOne(3 => 4-byte lengths)
    avcc.push(0xE1); // 3 bits reserved + numOfSequenceParameterSets(1)
    push_u16(&mut avcc, sps.len() as u16);
    avcc.extend_from_slice(sps);
    avcc.push(1u8); // numOfPictureParameterSets
    push_u16(&mut avcc, pps.len() as u16);
    avcc.extend_from_slice(pps);
    let avcc_box = bx(b"avcC", &avcc);

    let mut p = Vec::new();
    p.extend_from_slice(&[0u8; 6]);
    push_u16(&mut p, 1); // data_reference_index
    push_u16(&mut p, 0); // pre_defined
    push_u16(&mut p, 0); // reserved
    p.extend_from_slice(&[0u8; 12]); // pre_defined[3]
    push_u16(&mut p, width.min(u16::MAX as u32) as u16);
    push_u16(&mut p, height.min(u16::MAX as u32) as u16);
    push_u32(&mut p, 0x0048_0000); // horizresolution 72dpi
    push_u32(&mut p, 0x0048_0000); // vertresolution
    push_u32(&mut p, 0); // reserved
    push_u16(&mut p, 1); // frame_count
    p.extend_from_slice(&[0u8; 32]); // compressorname
    push_u16(&mut p, 0x0018); // depth
    push_u16(&mut p, 0xFFFF); // pre_defined = -1
    p.extend_from_slice(&avcc_box);
    Ok(bx(b"avc1", &p))
}

/// dinf > dref > (version/flags, entry_count = 1, url "same file").
///
/// Exactly one dref level: an earlier version nested a second dref inside the
/// first, which made every produced MP4 unreadable - the parser reads the
/// dref payload as the entry count and finds a box header instead.
fn build_dinf() -> Vec<u8> {
    let mut dref_payload = Vec::new();
    push_u32(&mut dref_payload, 1);
    dref_payload.extend_from_slice(&full_box(b"url ", 0, 1, &[]));
    bx(b"dinf", &full_box(b"dref", 0, 0, &dref_payload))
}

fn build_mp4a_sample_entry(params: &AudioParams, track_id: u32, avg_bitrate: u32) -> Vec<u8> {
    // AudioSpecificConfig
    let asc0 = (params.object_type << 3) | (params.sample_rate_index >> 1);
    let asc1 = ((params.sample_rate_index & 1) << 7) | (params.channels << 3);
    let mut dec_specific = vec![0x05u8, 0x02, asc0, asc1];
    let mut dec_config = Vec::new();
    dec_config.push(0x40); // objectTypeIndication = AAC
    dec_config.push(0x15); // streamType = audio, upstreamFlag=0, reserved=1
    dec_config.extend_from_slice(&[0u8; 3]); // bufferSizeDB
    push_u32(&mut dec_config, 0); // maxBitrate
    push_u32(&mut dec_config, avg_bitrate);
    dec_config.append(&mut dec_specific);
    // dec_config descriptor: tag 0x04 + length(1 byte, <128 here)
    // ES descriptor: tag 0x03
    let mut es = Vec::new();
    push_u16(&mut es, track_id.min(u16::MAX as u32) as u16); // ES_ID
    es.push(0); // flags
    es.push(0x04);
    es.push(dec_config.len() as u8);
    es.extend_from_slice(&dec_config);
    es.extend_from_slice(&[0x06, 0x01, 0x02]); // SLConfig
    let mut esds_body = Vec::new();
    esds_body.push(0x03);
    esds_body.push(es.len() as u8);
    esds_body.extend_from_slice(&es);
    let esds = full_box(b"esds", 0, 0, &esds_body);

    let mut p = Vec::new();
    p.extend_from_slice(&[0u8; 6]);
    push_u16(&mut p, 1);
    push_u16(&mut p, 0); // version
    push_u16(&mut p, 0); // revision
    push_u32(&mut p, 0); // vendor
    push_u16(&mut p, params.channels.max(1) as u16);
    push_u16(&mut p, 16); // samplesize
    push_u16(&mut p, 0); // compressionID
    push_u16(&mut p, 0); // packet size
    push_u32(&mut p, params.sample_rate << 16);
    p.extend_from_slice(&esds);
    bx(b"mp4a", &p)
}

fn tmp_paths(output: &Path) -> (PathBuf, PathBuf) {
    (
        output.with_extension("mp4v.tmp"),
        output.with_extension("mp4a.tmp"),
    )
}

fn remux_inner(input: &Path, output: &Path) -> Result<MuxStats> {
    let streams = probe_streams(input)?;
    let video_type = streams
        .iter()
        .find(|e| e.stream_type == 0x1B)
        .map(|e| e.pid);
    let Some(video_pid) = video_type else {
        let types: Vec<String> = streams
            .iter()
            .map(|e| format!("0x{:02X}", e.stream_type))
            .collect();
        bail!(
            "no H.264 video stream found (stream types: {}); native muxer supports H.264 + AAC only",
            types.join(", ")
        );
    };
    let audio_pid = streams
        .iter()
        .find(|e| e.stream_type == 0x0F)
        .map(|e| e.pid);
    if audio_pid.is_none() {
        if let Some(other) = streams
            .iter()
            .find(|e| e.stream_type != 0x1B && e.pid != video_pid)
        {
            bail!(
                "unsupported audio stream type 0x{:02X}; native muxer supports AAC (ADTS) only",
                other.stream_type
            );
        }
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let (video_tmp, audio_tmp) = tmp_paths(output);
    let video_file =
        File::create(&video_tmp).with_context(|| format!("creating {}", video_tmp.display()))?;
    let audio_file =
        File::create(&audio_tmp).with_context(|| format!("creating {}", audio_tmp.display()))?;
    let mut st = MuxState {
        video_writer: BufWriter::with_capacity(1 << 20, video_file),
        audio_writer: BufWriter::with_capacity(1 << 20, audio_file),
        video: Vec::new(),
        audio_sizes: Vec::new(),
        sps: None,
        pps: None,
        audio_params: None,
        audio_first_pts90: None,
    };

    let mut ts = open_ts(input)?;
    let mut video_pes: Option<PesBuf> = None;
    let mut audio_pes: Option<PesBuf> = None;
    while let Some((pid, pusi, payload)) = ts.next_packet() {
        if payload.is_empty() {
            continue;
        }
        let is_video = pid == video_pid;
        let is_audio = Some(pid) == audio_pid;
        if !is_video && !is_audio {
            continue;
        }
        let slot = if is_video {
            &mut video_pes
        } else {
            &mut audio_pes
        };
        if pusi {
            if let Some(prev) = slot.take() {
                if is_video {
                    if let (Some(pts), Some(dts)) = (prev.pts, prev.dts) {
                        handle_video_pes(&prev.data, pts, dts, &mut st)?;
                    }
                } else {
                    handle_audio_pes(&prev.data, prev.pts, &mut st)?;
                }
            }
            // Parse the new PES header eagerly; payload kept whole.
            let (sid, pts, dts, body) =
                parse_pes(&payload).unwrap_or((0, None, None, &payload[..]));
            let _ = sid;
            *slot = Some(PesBuf {
                pts,
                dts,
                data: body.to_vec(),
            });
        } else if let Some(buf) = slot {
            buf.data.extend_from_slice(&payload);
        }
    }
    if let Some(prev) = video_pes.take() {
        if let (Some(pts), Some(dts)) = (prev.pts, prev.dts) {
            handle_video_pes(&prev.data, pts, dts, &mut st)?;
        }
    }
    if let Some(prev) = audio_pes.take() {
        handle_audio_pes(&prev.data, prev.pts, &mut st)?;
    }
    st.video_writer.flush()?;
    st.audio_writer.flush()?;

    if st.video.is_empty() {
        bail!("no video samples found in TS");
    }
    let (sps, pps) = match (st.sps.take(), st.pps.take()) {
        (Some(s), Some(p)) => (s, p),
        _ => bail!("no SPS/PPS found in video stream"),
    };
    let (width, height) = parse_sps_dimensions(&sps)?;

    // --- Video timing normalization (90kHz TS clock) ---
    let base_dts = st.video[0].dts;
    let n = st.video.len();
    let pts_n: Vec<i64> = st.video.iter().map(|s| (s.pts - base_dts).max(0)).collect();
    let raw_dts_n: Vec<i64> = st.video.iter().map(|s| s.dts - base_dts).collect();
    let mut default_delta: i64 = 3600;
    for w in raw_dts_n.windows(2) {
        if w[1] > w[0] {
            default_delta = w[1] - w[0];
            break;
        }
    }
    let mut durations: Vec<u64> = Vec::with_capacity(n);
    let mut dts_adj: Vec<i64> = Vec::with_capacity(n);
    let mut prev_delta = default_delta;
    let mut acc: i64 = 0;
    for i in 0..n {
        let d = if i + 1 < n {
            let raw = raw_dts_n[i + 1] - raw_dts_n[i];
            if raw > 0 {
                prev_delta = raw;
                raw
            } else {
                prev_delta
            }
        } else {
            prev_delta
        };
        durations.push(d.max(1) as u64);
        dts_adj.push(acc);
        acc += d.max(1);
    }
    let video_media_duration = acc as u64;
    let ctts: Vec<i64> = pts_n
        .iter()
        .zip(dts_adj.iter())
        .map(|(p, d)| p - d)
        .collect();
    let video_first_pts = pts_n[0];
    let min_pts = *pts_n.iter().min().unwrap_or(&0);
    let track_end_pts = pts_n
        .iter()
        .zip(durations.iter())
        .map(|(p, d)| p + *d as i64)
        .max()
        .unwrap_or(0);
    let video_presentation_duration = (track_end_pts - min_pts).max(0) as u64;
    let video_elst_first = if min_pts > 0 { min_pts } else { 0 };
    let _ = video_first_pts;
    let video_sizes: Vec<u32> = st.video.iter().map(|s| s.size).collect();
    let video_keyframes: Vec<u32> = st
        .video
        .iter()
        .enumerate()
        .filter(|(_, s)| s.key)
        .map(|(i, _)| (i + 1) as u32)
        .collect();
    let video_data_len: u64 = video_sizes.iter().map(|s| *s as u64).sum();

    // --- Audio timing ---
    let has_audio = audio_pid.is_some() && !st.audio_sizes.is_empty();
    let (audio_params, audio_durations, audio_media_duration, audio_first_pts_sr, audio_data_len) =
        if has_audio {
            let params = st
                .audio_params
                .context("audio stream present but no AAC frames decoded")?;
            let first90 = st.audio_first_pts90.unwrap_or(base_dts);
            let first_sr = (((first90 - base_dts) as i128 * params.sample_rate as i128 + 45000)
                / 90000)
                .max(0) as i64;
            let durs = vec![1024u64; st.audio_sizes.len()];
            let media = (st.audio_sizes.len() as u64) * 1024;
            let bytes: u64 = st.audio_sizes.iter().map(|s| *s as u64).sum();
            (Some(params), durs, media, first_sr, bytes)
        } else {
            (None, Vec::new(), 0, 0, 0)
        };
    let audio_elst_first = if audio_first_pts_sr > 0 {
        audio_first_pts_sr
    } else {
        0
    };

    // --- Layout: ftyp | moov | mdat(video samples chunk, then audio chunk) ---
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(b"isom");
    push_u32(&mut ftyp, 512);
    for compat in [b"isom", b"iso2", b"avc1", b"mp41"] {
        ftyp.extend_from_slice(compat);
    }
    let ftyp_box = bx(b"ftyp", &ftyp);

    let avc_entry = build_avc_sample_entry(&sps, &pps, width, height)?;
    let video_tkhd_duration = ms_duration(video_presentation_duration, 90000);
    let audio_tkhd_duration = has_audio
        .then(|| ms_duration(audio_media_duration, audio_params.unwrap().sample_rate))
        .unwrap_or(0);
    let movie_duration = video_tkhd_duration.max(audio_tkhd_duration);

    let build_moov = |video_off: u32, audio_off: u32| -> Result<Vec<u8>> {
        let mut mvhd = Vec::new();
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 1000);
        push_u32(&mut mvhd, movie_duration);
        push_u32(&mut mvhd, 0x0001_0000); // rate
        push_u16(&mut mvhd, 0x0100); // volume
        push_u16(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            push_u32(&mut mvhd, m);
        }
        mvhd.extend_from_slice(&[0u8; 24]);
        push_u32(&mut mvhd, if has_audio { 3 } else { 2 }); // next_track_id
        let mvhd_box = full_box(b"mvhd", 0, 0, &mvhd);

        let video_trak = build_trak(
            true,
            1,
            90000,
            video_media_duration,
            video_elst_first,
            video_presentation_duration,
            &video_sizes,
            &durations,
            &video_keyframes,
            Some(&ctts),
            video_off,
            width,
            height,
            &avc_entry,
        )?;

        let mut inner = mvhd_box;
        inner.extend_from_slice(&video_trak);
        if let Some(params) = audio_params {
            let avg_bitrate = if audio_media_duration > 0 {
                ((audio_data_len * 8 * params.sample_rate as u64) / audio_media_duration) as u32
            } else {
                0
            };
            let mp4a_entry = build_mp4a_sample_entry(&params, 2, avg_bitrate);
            let audio_trak = build_trak(
                false,
                2,
                params.sample_rate,
                audio_media_duration,
                audio_elst_first,
                audio_media_duration,
                &st.audio_sizes,
                &audio_durations,
                &[],
                None,
                audio_off,
                0,
                0,
                &mp4a_entry,
            )?;
            inner.extend_from_slice(&audio_trak);
        }
        Ok(bx(b"moov", &inner))
    };

    let probe_moov = build_moov(0, 0)?;
    let mdat_payload_len = video_data_len + audio_data_len;
    if mdat_payload_len + 8 > u32::MAX as u64 - 8 {
        bail!(
            "output too large for 32-bit MP4 (>{} GB)",
            u32::MAX / 1_000_000_000
        );
    }
    let video_chunk_off = (ftyp_box.len() + probe_moov.len() + 8) as u64;
    let audio_chunk_off = video_chunk_off + video_data_len;
    if audio_chunk_off > u32::MAX as u64 {
        bail!("chunk offset too large for 32-bit MP4");
    }
    let moov = build_moov(video_chunk_off as u32, audio_chunk_off as u32)?;
    debug_assert_eq!(moov.len(), probe_moov.len());

    {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(output)?);
        out.write_all(&ftyp_box)?;
        out.write_all(&moov)?;
        let mut mdat_header = Vec::with_capacity(8);
        push_u32(&mut mdat_header, (mdat_payload_len + 8) as u32);
        mdat_header.extend_from_slice(b"mdat");
        out.write_all(&mdat_header)?;
        let mut vf = File::open(&video_tmp)?;
        std::io::copy(&mut vf, &mut out)?;
        if has_audio {
            let mut af = File::open(&audio_tmp)?;
            std::io::copy(&mut af, &mut out)?;
        }
        out.flush()?;
    }

    Ok(MuxStats {
        video_samples: n,
        audio_samples: st.audio_sizes.len(),
        width,
        height,
        audio_sample_rate: audio_params.map(|p| p.sample_rate).unwrap_or(0),
    })
}

/// Remux an MPEG-TS file (H.264 + AAC) to MP4 without ffmpeg.
pub fn remux_ts_to_mp4(input: &Path, output: &Path) -> Result<MuxStats> {
    let (video_tmp, audio_tmp) = tmp_paths(output);
    let result = remux_inner(input, output);
    let _ = std::fs::remove_file(&video_tmp);
    let _ = std::fs::remove_file(&audio_tmp);
    if result.is_err() {
        // Never leave a half-written MP4 behind.
        let _ = std::fs::remove_file(output);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn sps_dimensions_from_real_stream() {
        // SPS from a real 480p HLS segment (854x480).
        let sps = hex_bytes("674d4028b902206c1ef37ff828002808800000030080000019078c18c23000000001");
        assert_eq!(parse_sps_dimensions(&sps).unwrap(), (854, 480));
    }

    #[test]
    fn adts_header_real_frame() {
        // ff f1 4c 80 ... => AAC LC, 48kHz, 2 channels
        let hdr = [0xFF, 0xF1, 0x4C, 0x80, 0x05, 0xBF, 0xFC];
        let (params, header_len, _frame_len) = parse_adts_header(&hdr).unwrap();
        assert_eq!(params.object_type, 2);
        assert_eq!(params.sample_rate, 48000);
        assert_eq!(params.channels, 2);
        assert_eq!(header_len, 7);
    }

    #[test]
    fn dinf_has_exactly_one_dref_level() {
        let dinf = build_dinf();
        // dinf header: size + type
        assert_eq!(&dinf[4..8], b"dinf");
        let dinf_size = u32::from_be_bytes([dinf[0], dinf[1], dinf[2], dinf[3]]) as usize;
        assert_eq!(dinf_size, dinf.len(), "dinf size must match its bytes");
        // first child must be dref, not another dinf or dref
        assert_eq!(&dinf[12..16], b"dref");
        let dref_size = u32::from_be_bytes([dinf[8], dinf[9], dinf[10], dinf[11]]) as usize;
        assert_eq!(dref_size, dinf.len() - 8, "dref must fill dinf");
        // dref payload: version/flags (4) then entry_count (1)
        assert_eq!(&dinf[16..20], &[0, 0, 0, 0], "dref version/flags");
        assert_eq!(&dinf[20..24], &[0, 0, 0, 1], "exactly one data reference");
        // the single entry is a self-contained url box
        assert_eq!(&dinf[28..32], b"url ");
        assert_eq!(&dinf[32..36], &[0, 0, 0, 1], "url flag: media in this file");
        assert_eq!(dinf.len(), 36, "dinf is 36 bytes when written correctly");
    }

    #[test]
    fn pat_pmt_parse_probe_fixture() {
        // Minimal PAT/PMT sections are exercised via full-file tests;
        // here just ensure garbage does not panic.
        assert!(parse_pat(&[0, 0]).is_none());
        let _ = parse_pmt(&[0, 2]);
        let _ = split_nals(b"\x00\x00\x00\x01\x67\x4d\x00\x00\x01\x68\xee");
    }
}
