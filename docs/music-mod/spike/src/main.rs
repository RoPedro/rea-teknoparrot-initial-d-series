//! Spike: put one song in Initial D 8's 20 race-song slots of IniD8.xwb.
//!
//! build <IniD8.xwb> <song.flac> <out.xwb>   copy the bank, append the song as PCM, point slots at it
//! check <bank.xwb>                         print the song slots, check sizes
//! wav <bank.xwb> <index> <out.wav>         write a PCM slot back out as a WAV (to listen)

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};

const SONGS: std::ops::RangeInclusive<usize> = 11147..=11166;
const ALIGN: u64 = 2048;

struct Bank {
    head: Vec<u8>, // header + bank data + entry table + gap, up to the wave data
    segs: [(u32, u32); 5],
    count: usize,
    esz: usize,
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn read_bank(f: &mut File) -> io::Result<Bank> {
    let mut h = [0u8; 52];
    f.read_exact(&mut h)?;
    assert_eq!(&h[0..4], b"WBND", "not a wave bank");
    assert_eq!(u32le(&h, 4), 45, "content version");
    let mut segs = [(0, 0); 5];
    for (i, s) in segs.iter_mut().enumerate() {
        *s = (u32le(&h, 12 + i * 8), u32le(&h, 16 + i * 8));
    }
    let data_start = segs[4].0 as usize;
    let mut head = vec![0u8; data_start];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut head)?;
    let bd = segs[0].0 as usize;
    let count = u32le(&head, bd + 4) as usize;
    let esz = u32le(&head, bd + 72) as usize;
    Ok(Bank { head, segs, count, esz })
}

fn entry(b: &Bank, i: usize) -> [u32; 6] {
    let o = b.segs[1].0 as usize + i * b.esz;
    std::array::from_fn(|k| u32le(&b.head, o + k * 4))
}

fn set_entry(b: &mut Bank, i: usize, e: [u32; 6]) {
    let o = b.segs[1].0 as usize + i * b.esz;
    for (k, v) in e.iter().enumerate() {
        b.head[o + k * 4..o + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
}

fn describe(e: [u32; 6]) -> String {
    let f = e[1];
    let tag = ["PCM", "XMA", "ADPCM", "WMA"][(f & 3) as usize];
    let (ch, rate, ba, bps) = ((f >> 2) & 7, (f >> 5) & 0x3ffff, (f >> 23) & 0xff, f >> 31);
    let samples = e[0] >> 4;
    format!(
        "{tag} ch{ch} {rate} Hz ba{ba} bps{bps} flags{:x} {:.1}s off={} len={} loop={}+{}",
        e[0] & 0xf,
        samples as f64 / rate as f64,
        e[2],
        e[3],
        e[4],
        e[5]
    )
}

/// Interleaved stereo i16 at 44.1 kHz.
fn decode_flac(path: &str) -> Vec<i16> {
    use symphonia::core::{audio::SampleBuffer, codecs::DecoderOptions, formats::FormatOptions,
        io::MediaSourceStream, meta::MetadataOptions, probe::Hint};
    let src = File::open(path).expect("song");
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("flac");
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .expect("probe");
    let mut format = probed.format;
    let track = format.default_track().expect("track").clone();
    let p = &track.codec_params;
    assert_eq!(p.sample_rate, Some(44100), "spike: 44.1 kHz only");
    assert_eq!(p.channels.map(|c| c.count()), Some(2), "spike: stereo only");
    let mut dec = symphonia::default::get_codecs()
        .make(p, &DecoderOptions::default())
        .expect("decoder");
    let mut out = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(e))
                if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => panic!("{e}"),
        };
        let buf = dec.decode(&packet).expect("decode");
        let mut sb = SampleBuffer::<i16>::new(buf.capacity() as u64, *buf.spec());
        sb.copy_interleaved_ref(buf);
        out.extend_from_slice(sb.samples());
    }
    out
}

fn build(src: &str, song: &str, out: &str) -> io::Result<()> {
    build_slots(src, song, &SONGS.collect::<Vec<_>>(), out)
}

fn build_slots(src: &str, song: &str, slots: &[usize], out: &str) -> io::Result<()> {
    let mut f = File::open(src)?;
    let mut b = read_bank(&mut f)?;
    let pcm = decode_flac(song);
    let frames = (pcm.len() / 2) as u32;
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    let old_len = b.segs[4].1 as u64;
    let at = old_len.div_ceil(ALIGN) * ALIGN; // relative to the data segment
    let padded = (bytes.len() as u64).div_ceil(ALIGN) * ALIGN;
    // PCM, 2 channels, 44100 Hz, block align 4, 16-bit
    let format = (2 << 2) | (44100 << 5) | (4 << 23) | (1 << 31);
    for &i in slots {
        let old = entry(&b, i);
        set_entry(&mut b, i, [(frames << 4) | (old[0] & 0xf), format, at as u32, bytes.len() as u32, 0, frames]);
    }
    let new_len = at + padded;
    b.head[48..52].copy_from_slice(&(new_len as u32).to_le_bytes()); // segment 4 length
    let mut w = BufWriter::with_capacity(1 << 22, File::create(out)?);
    w.write_all(&b.head)?;
    f.seek(SeekFrom::Start(b.segs[4].0 as u64))?;
    let copied = io::copy(&mut BufReader::with_capacity(1 << 22, f.take(old_len)), &mut w)?;
    assert_eq!(copied, old_len);
    w.write_all(&vec![0u8; (at - old_len) as usize])?;
    w.write_all(&bytes)?;
    w.write_all(&vec![0u8; (padded - bytes.len() as u64) as usize])?;
    w.flush()?;
    println!("song: {frames} frames ({:.1}s), {} bytes at data+{at}", frames as f64 / 44100.0, bytes.len());
    Ok(())
}

fn check(path: &str) -> io::Result<()> {
    let mut f = File::open(path)?;
    let b = read_bank(&mut f)?;
    let size = f.metadata()?.len();
    println!("entries {} esz {} data {}+{} file {size}", b.count, b.esz, b.segs[4].0, b.segs[4].1);
    assert_eq!(b.segs[4].0 as u64 + b.segs[4].1 as u64, size, "data segment must end the file");
    for i in (SONGS.start() - 1)..=(SONGS.end() + 1) {
        let e = entry(&b, i);
        assert!(e[2] as u64 + e[3] as u64 <= b.segs[4].1 as u64, "entry {i} past the data");
        println!("{i}: {}", describe(e));
    }
    Ok(())
}

fn wav(path: &str, index: usize, out: &str) -> io::Result<()> {
    let mut f = File::open(path)?;
    let b = read_bank(&mut f)?;
    let e = entry(&b, index);
    assert_eq!(e[1] & 3, 0, "PCM slots only");
    let mut data = vec![0u8; e[3] as usize];
    f.seek(SeekFrom::Start(b.segs[4].0 as u64 + e[2] as u64))?;
    f.read_exact(&mut data)?;
    let mut w = BufWriter::new(File::create(out)?);
    let n = data.len() as u32;
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + n).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    for v in [16u32] { w.write_all(&v.to_le_bytes())?; }
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&2u16.to_le_bytes())?;
    w.write_all(&44100u32.to_le_bytes())?;
    w.write_all(&(44100u32 * 4).to_le_bytes())?;
    w.write_all(&4u16.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&n.to_le_bytes())?;
    w.write_all(&data)?;
    Ok(())
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

/// XACT volume byte → dB (MonoGame's XactHelpers fit, -96…+6 dB).
fn xact_volume_db(v: u8) -> f64 {
    (-96.0 - 67.7385212334047) / (1.0 + (v as f64 / 80.1748600297963).powf(1.18233225281204))
        + 67.7385212334047
}

struct Cue {
    name: String,
    complex: bool,
    wave: Option<u16>,
    volume: u8,
    category: u16,
}

/// Cues of a simple-cue-only XSB (content version 45).
fn read_xsb(path: &str) -> Vec<Cue> {
    let x = std::fs::read(path).expect("xsb");
    assert_eq!(&x[0..4], b"SDBK");
    let n_simple = u16le(&x, 0x13) as usize;
    let n_complex = u16le(&x, 0x15) as usize;
    assert_eq!(n_complex, 0, "spike: simple cues only");
    let simple = u32le(&x, 0x22) as usize;
    let hash_vals = u32le(&x, 0x42) as usize;
    (0..n_simple)
        .map(|i| {
            let s = u32le(&x, simple + i * 5 + 1) as usize;
            let name_at = u32le(&x, hash_vals + i * 6) as usize;
            let end = x[name_at..].iter().position(|&c| c == 0).unwrap();
            let flags = x[s];
            let complex = flags & 1 != 0;
            // complex: numClips, (no RPC/DSP here), clips of {volume u8, offset u32, filter u32};
            // a clip: numEvents, then {info u32 (type: low 5 bits), random u16, unknown u8,
            // flags u8, wave u16, bank u8, loops u8, pan…} for a play-wave event (type 1)
            let wave = if !complex {
                Some(u16le(&x, s + 9))
            } else if flags & 0x1e == 0 && x[s + 9] == 1 {
                let clip = u32le(&x, s + 11) as usize;
                (x[clip] == 1 && u32le(&x, clip + 1) & 0x1f == 1).then(|| u16le(&x, clip + 9))
            } else {
                None
            };
            Cue {
                name: String::from_utf8_lossy(&x[name_at..name_at + end]).into_owned(),
                complex,
                wave,
                volume: x[s + 3],
                category: u16le(&x, s + 1),
            }
        })
        .collect()
}

fn map(xsb: &str, filter: &str) {
    for c in read_xsb(xsb).iter().filter(|c| c.name.contains(filter)) {
        println!(
            "{:<50} wave {:>5} cat {} vol {:#04x}{}",
            c.name,
            c.wave.map(|w| w.to_string()).unwrap_or("-".into()),
            c.category,
            c.volume,
            if c.complex { " COMPLEX" } else { "" }
        );
    }
}

/// MS-ADPCM (XACT ADPCM) stereo/mono decode of one entry to interleaved i16.
fn decode_entry(f: &mut File, b: &Bank, e: [u32; 6]) -> Vec<i16> {
    let fmt = e[1];
    let ch = ((fmt >> 2) & 7) as usize;
    let mut data = vec![0u8; e[3] as usize];
    f.seek(SeekFrom::Start(b.segs[4].0 as u64 + e[2] as u64)).unwrap();
    f.read_exact(&mut data).unwrap();
    match fmt & 3 {
        0 => return data.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect(),
        2 => {}
        t => panic!("format {t}"),
    }
    const C1: [i32; 7] = [256, 512, 0, 192, 240, 460, 392];
    const C2: [i32; 7] = [0, -256, 0, 64, 0, -208, -232];
    const AD: [i32; 16] = [230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230];
    let block = (((fmt >> 23) & 0xff) as usize + 22) * ch;
    let mut out = Vec::with_capacity(data.len() * 2);
    for blk in data.chunks(block) {
        if blk.len() < 7 * ch {
            break;
        }
        let mut pred = [0usize; 2];
        let mut delta = [0i32; 2];
        let mut s1 = [0i32; 2];
        let mut s2 = [0i32; 2];
        for c in 0..ch {
            pred[c] = (blk[c] as usize).min(6);
            delta[c] = i16::from_le_bytes([blk[ch + 2 * c], blk[ch + 2 * c + 1]]) as i32;
            s1[c] = i16::from_le_bytes([blk[3 * ch + 2 * c], blk[3 * ch + 2 * c + 1]]) as i32;
            s2[c] = i16::from_le_bytes([blk[5 * ch + 2 * c], blk[5 * ch + 2 * c + 1]]) as i32;
        }
        for c in 0..ch { out.push(s2[c] as i16); }
        for c in 0..ch { out.push(s1[c] as i16); }
        let mut c = 0;
        for &byte in &blk[7 * ch..] {
            for nib in [byte >> 4, byte & 0xf] {
                let signed = if nib >= 8 { nib as i32 - 16 } else { nib as i32 };
                let p = (s1[c] * C1[pred[c]] + s2[c] * C2[pred[c]]) >> 8;
                let v = (p + signed * delta[c]).clamp(-32768, 32767);
                s2[c] = s1[c];
                s1[c] = v;
                delta[c] = ((AD[nib as usize] * delta[c]) >> 8).max(16);
                out.push(v as i16);
                c = (c + 1) % ch;
            }
        }
    }
    out
}

/// RMS and peak in dBFS.
fn level(pcm: &[i16]) -> (f64, f64) {
    let sum: f64 = pcm.iter().map(|&s| (s as f64).powi(2)).sum();
    let rms = (sum / pcm.len() as f64).sqrt() / 32768.0;
    let peak = pcm.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0) as f64 / 32768.0;
    let d: f64 = pcm.windows(2).map(|w| (w[1] as f64 - w[0] as f64).powi(2)).sum();
    eprintln!("    roughness {:.3} (music ~0.1-0.4, noise ~1.4)", (d / sum).sqrt());
    (20.0 * rms.log10(), 20.0 * peak.log10())
}

fn loud(xwb: &str, xsb: &str, filter: &str) -> io::Result<()> {
    let mut f = File::open(xwb)?;
    let b = read_bank(&mut f)?;
    for c in read_xsb(xsb).iter().filter(|c| c.name.contains(filter)) {
        let Some(w) = c.wave else { continue };
        let pcm = decode_entry(&mut f, &b, entry(&b, w as usize));
        let (rms, peak) = level(&pcm);
        println!("{:<50} wave {w:>5}  RMS {rms:6.1} dBFS  peak {peak:5.1}  cue vol {:#04x}", c.name, c.volume);
    }
    Ok(())
}

/// Copy of `src` with the waves of the cues named in `cues` replaced by `song`.
fn build_cues(src: &str, xsb: &str, song: &str, cues: &[&str], out: &str) -> io::Result<()> {
    let all = read_xsb(xsb);
    let waves: Vec<usize> = cues
        .iter()
        .map(|n| all.iter().find(|c| c.name == *n).and_then(|c| c.wave).unwrap_or_else(|| panic!("no simple cue {n}")) as usize)
        .collect();
    build_slots(src, song, &waves, out)
}

fn main() -> io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("map") => Ok(map(&a[2], a.get(3).map(String::as_str).unwrap_or(""))),
        Some("loud") => loud(&a[2], &a[3], &a[4]),
        Some("song-level") => {
            let (r, p) = level(&decode_flac(&a[2]));
            println!("RMS {r:.1} dBFS  peak {p:.1}");
            Ok(())
        }
        Some("build-cues") => {
            let cues: Vec<&str> = a[6..].iter().map(String::as_str).collect();
            build_cues(&a[2], &a[3], &a[4], &cues, &a[5])
        }
        Some("build") => build(&a[2], &a[3], &a[4]),
        Some("check") => check(&a[2]),
        Some("wav") => wav(&a[2], a[3].parse().unwrap(), &a[4]),
        _ => {
            eprintln!("usage: build <bank> <song.flac> <out> | check <bank> | wav <bank> <index> <out.wav>");
            std::process::exit(2)
        }
    }
}
