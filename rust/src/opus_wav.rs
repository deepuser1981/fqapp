//! Opus-in-MP4 → WAV 转码。
//!
//! 鸿蒙 AVPlayer 不支持 Opus（番茄「智能朗读」就是 Opus/dOps），所以这里用
//! 交叉编译好的 libopus 把样例逐帧解成 PCM，写成 16bit WAV 交给 AVPlayer。
//! 只处理已经解密过的 MP4（CENC 解密由 `endpoints::video::download_and_save` 完成）。

use std::ffi::c_void;
use std::fs;
use std::path::Path;

#[link(name = "opus", kind = "static")]
extern "C" {
    fn opus_decoder_create(fs: i32, channels: i32, error: *mut i32) -> *mut c_void;
    fn opus_decode(
        st: *mut c_void,
        data: *const u8,
        len: i32,
        pcm: *mut i16,
        frame_size: i32,
        decode_fec: i32,
    ) -> i32;
    fn opus_decoder_destroy(st: *mut c_void);
}

struct Mp4Box {
    typ: [u8; 4],
    body: usize,
    end: usize,
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    if at + 4 > data.len() {
        return None;
    }
    Some(u32::from_be_bytes([
        data[at],
        data[at + 1],
        data[at + 2],
        data[at + 3],
    ]))
}

fn read_u64(data: &[u8], at: usize) -> Option<u64> {
    let hi = read_u32(data, at)? as u64;
    let lo = read_u32(data, at + 4)? as u64;
    Some((hi << 32) | lo)
}

fn children(data: &[u8], start: usize, end: usize) -> Vec<Mp4Box> {
    let mut out = Vec::new();
    let mut at = start;
    while at + 8 <= end {
        let size = match read_u32(data, at) {
            Some(v) => v as u64,
            None => break,
        };
        let typ = [data[at + 4], data[at + 5], data[at + 6], data[at + 7]];
        let (body, total) = if size == 1 {
            match read_u64(data, at + 8) {
                Some(v) => (at + 16, v),
                None => break,
            }
        } else if size == 0 {
            (at + 8, (end - at) as u64)
        } else {
            (at + 8, size)
        };
        let stop = at + total as usize;
        if stop > end || stop <= at {
            break;
        }
        out.push(Mp4Box { typ, body, end: stop });
        at = stop;
    }
    out
}

/// 从指定偏移扫描子 box（sample entry 有 28 字节音频固定字段，不能从 body 开始扫）
fn child_from(data: &[u8], start: usize, end: usize, typ: &[u8; 4]) -> Option<Mp4Box> {
    children(data, start, end).into_iter().find(|b| &b.typ == typ)
}

fn child<'a>(data: &'a [u8], parent: &Mp4Box, typ: &[u8; 4]) -> Option<Mp4Box> {
    children(data, parent.body, parent.end)
        .into_iter()
        .find(|b| &b.typ == typ)
}

fn descend(data: &[u8], mut b: Mp4Box, path: &[[u8; 4]]) -> Option<Mp4Box> {
    for step in path {
        b = child(data, &b, step)?;
    }
    Some(b)
}

struct OpusTrack {
    channels: u16,
    input_rate: u32,
    pre_skip: u16,
    sample_sizes: Vec<u32>,
    chunk_offsets: Vec<u64>,
    /// (first_chunk, samples_per_chunk)
    stsc: Vec<(u32, u32)>,
}

fn parse_track(data: &[u8]) -> Result<OpusTrack, String> {
    let moov = children(data, 0, data.len())
        .into_iter()
        .find(|b| &b.typ == b"moov")
        .ok_or("moov not found")?;
    let traks: Vec<Mp4Box> = children(data, moov.body, moov.end)
        .into_iter()
        .filter(|b| &b.typ == b"trak")
        .collect();
    for trak in traks {
        let stbl = match descend(data, Mp4Box { typ: trak.typ, body: trak.body, end: trak.end }, &[*b"mdia", *b"minf", *b"stbl"]) {
            Some(v) => v,
            None => continue,
        };
        let stsd = match child(data, &stbl, b"stsd") {
            Some(v) => v,
            None => continue,
        };
        // stsd: version/flags(4) + entry_count(4) + sample entry
        let entry = children(data, stsd.body + 8, stsd.end).into_iter().next();
        let entry = match entry {
            Some(v) => v,
            None => continue,
        };
        // audio sample entry: 8 header + 28 fixed fields, then child boxes
        // 音频 sample entry：8 字节头部 + 28 字节固定字段（version/revision/vendor/
        // channels/sampleSize/compressionId/packetSize/sampleRate）之后才是子 box
        let dops = child_from(data, entry.body + 28, entry.end, b"dOps");
        let dops = match dops {
            Some(v) => v,
            None => continue,
        };
        let p = dops.body;
        if p + 12 > data.len() {
            return Err("dOps too short".into());
        }
        let _version = data[p];
        let channels = data[p + 1] as u16;
        let pre_skip = u16::from_be_bytes([data[p + 2], data[p + 3]]);
        let input_rate = read_u32(data, p + 4).ok_or("dOps rate")?;

        let stsz = child(data, &stbl, b"stsz").ok_or("stsz missing")?;
        let default_size = read_u32(data, stsz.body + 4).ok_or("stsz field")?;
        let count = read_u32(data, stsz.body + 8).ok_or("stsz count")? as usize;
        let mut sample_sizes = Vec::with_capacity(count);
        if default_size == 0 {
            for i in 0..count {
                let at = stsz.body + 12 + i * 4;
                sample_sizes.push(read_u32(data, at).ok_or("stsz entry")?);
            }
        } else {
            sample_sizes = vec![default_size; count];
        }

        let co = child(data, &stbl, b"co64");
        let mut chunk_offsets = Vec::new();
        if let Some(co) = co {
            let n = read_u32(data, co.body + 4).ok_or("co64 count")? as usize;
            for i in 0..n {
                chunk_offsets.push(read_u64(data, co.body + 8 + i * 8).ok_or("co64 entry")?);
            }
        } else if let Some(stco) = child(data, &stbl, b"stco") {
            let n = read_u32(data, stco.body + 4).ok_or("stco count")? as usize;
            for i in 0..n {
                chunk_offsets.push(read_u32(data, stco.body + 8 + i * 4).ok_or("stco entry")? as u64);
            }
        }
        if chunk_offsets.is_empty() {
            return Err("no chunk offsets".into());
        }

        let stsc = child(data, &stbl, b"stsc").ok_or("stsc missing")?;
        let n = read_u32(data, stsc.body + 4).ok_or("stsc count")? as usize;
        let mut runs = Vec::with_capacity(n);
        for i in 0..n {
            let at = stsc.body + 8 + i * 12;
            let first = read_u32(data, at).ok_or("stsc first")?;
            let per = read_u32(data, at + 4).ok_or("stsc per")?;
            runs.push((first, per));
        }

        return Ok(OpusTrack {
            channels,
            input_rate,
            pre_skip,
            sample_sizes,
            chunk_offsets,
            stsc: runs,
        });
    }
    Err("no opus track".into())
}

/// 把已经解密的 Opus-in-MP4 转成 16bit PCM WAV，返回输出路径。
pub fn transcode_opus_mp4_to_wav(input: &Path, output: &Path) -> Result<(), String> {
    let data = fs::read(input).map_err(|e| format!("read: {e}"))?;
    let track = parse_track(&data)?;
    if track.channels == 0 || track.channels > 2 {
        return Err(format!("unsupported channels {}", track.channels));
    }

    let mut enc_err: i32 = 0;
    let dec = unsafe { opus_decoder_create(48000, track.channels as i32, &mut enc_err) };
    if dec.is_null() || enc_err != 0 {
        return Err(format!("opus_decoder_create failed: {enc_err}"));
    }

    // 每个 sample 在文件里的偏移：按 chunk 顺序累加
    let mut offsets = Vec::with_capacity(track.sample_sizes.len());
    let mut sample_index = 0usize;
    let chunk_count = track.chunk_offsets.len();
    for chunk in 0..chunk_count {
        let chunk_number = (chunk + 1) as u32;
        let mut per = 0u32;
        for (first, samples) in &track.stsc {
            if *first <= chunk_number {
                per = *samples;
            } else {
                break;
            }
        }
        let mut at = track.chunk_offsets[chunk] as usize;
        for _ in 0..per {
            if sample_index >= track.sample_sizes.len() {
                break;
            }
            offsets.push((at, track.sample_sizes[sample_index] as usize));
            at += track.sample_sizes[sample_index] as usize;
            sample_index += 1;
        }
    }

    let max_frame = 5760i32; // 120ms @48k per channel
    let mut pcm = vec![0i16; (max_frame as usize) * (track.channels as usize)];
    let mut out_pcm: Vec<i16> = Vec::new();
    for (offset, size) in offsets {
        if offset + size > data.len() || size == 0 {
            continue;
        }
        let packet = &data[offset..offset + size];
        let decoded = unsafe {
            opus_decode(
                dec,
                packet.as_ptr(),
                size as i32,
                pcm.as_mut_ptr(),
                max_frame,
                0,
            )
        };
        if decoded < 0 {
            continue;
        }
        let samples = decoded as usize * track.channels as usize;
        out_pcm.extend_from_slice(&pcm[..samples]);
    }
    unsafe { opus_decoder_destroy(dec) };

    if out_pcm.is_empty() {
        return Err("no audio decoded".into());
    }
    // 丢掉 pre-skip（编码器起始延迟）
    let skip = (track.pre_skip as usize) * (track.channels as usize);
    let pcm_slice = if skip < out_pcm.len() { &out_pcm[skip..] } else { &out_pcm[..] };

    let channels = track.channels as u16;
    let sample_rate: u32 = 48000;
    let byte_len = (pcm_slice.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + byte_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + byte_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
    wav.extend_from_slice(&(channels * 2).to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&byte_len.to_le_bytes());
    for s in pcm_slice {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(output, &wav).map_err(|e| format!("write: {e}"))?;
    log::info!(
        "opus->wav: {} samples, {} Hz, {} ch (input {} Hz, pre_skip {})",
        pcm_slice.len() / channels as usize,
        sample_rate,
        channels,
        track.input_rate,
        track.pre_skip
    );
    Ok(())
}


