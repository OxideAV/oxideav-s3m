//! Synthetic S3M fixture: exercises the full header → pattern →
//! samples → decoder pipeline without relying on a real .s3m file.
//!
//! The fixture lays out a tiny 4-channel module with one 16-sample
//! square-wave PCM instrument and one pattern that triggers that
//! instrument at a few pitches.

use oxideav_core::CodecRegistry;
use oxideav_core::ContainerRegistry;
use oxideav_core::{CodecId, CodecParameters, Error, Frame, Packet, TimeBase};
use oxideav_s3m::container::OUTPUT_SAMPLE_RATE;
use oxideav_s3m::decoder;
use oxideav_s3m::header::{S3M_SIGNATURE, parse_header};
use oxideav_s3m::pattern::unpack_all;
use oxideav_s3m::samples::extract_samples;

/// Build a minimal valid S3M byte sequence.
///
/// Layout (offsets fed in sequence — we track them manually):
/// ```text
///   0x00..0x60   Top-level header (96 bytes)
///   0x60..0x62   Order table (2 entries: pattern 0, 0xFF end)
///   0x62..0x64   Instrument parapointer table (1 entry)
///   0x64..0x66   Pattern parapointer table (1 entry)
///   align to 16  Instrument header (80 bytes)
///   align to 16  Pattern body (2-byte length + packed records)
///   align to 16  Sample body (16 bytes of 8-bit unsigned)
/// ```
fn build_synth_s3m() -> (Vec<u8>, SynthLayout) {
    let mut out = vec![0u8; 0x60];

    // 0x00: song name (up to 27 chars + 0x00).
    let name = b"SYNTH-TEST";
    out[..name.len()].copy_from_slice(name);
    out[0x1C] = 0x1A; // EOT marker
    out[0x1D] = 0x10; // type = S3M

    // Counts: 2 orders, 1 inst, 1 pattern.
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    // flags
    out[0x26..0x28].copy_from_slice(&0u16.to_le_bytes());
    // tracker version
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    // FFI: 2 = unsigned samples (the common ST3 case)
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    // Signature.
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    // Global volume = 64.
    out[0x30] = 64;
    // Initial speed = 6.
    out[0x31] = 6;
    // Initial tempo = 125.
    out[0x32] = 125;
    // Master volume = 0x30 | 0x80 (stereo).
    out[0x33] = 0x30 | 0x80;
    // Default-pan flag: not 0xFC (use channel-derived pans).
    out[0x35] = 0x00;
    // Channel settings: 4 active channels (slots 0..=3), rest 0xFF.
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = if i < 4 { i as u8 } else { 0xFF };
    }

    // Order table (2 bytes): pattern 0, 0xFF end.
    out.extend_from_slice(&[0, 0xFF]);
    // Instrument parapointer table (2 bytes): placeholder, patched below.
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    // Pattern parapointer table (2 bytes): placeholder, patched below.
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);

    // Pad to next 16-byte boundary for the instrument header.
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    assert_eq!(inst_off % 16, 0);
    let inst_parapointer = (inst_off >> 4) as u16;

    // 80-byte instrument header.
    let mut inst = vec![0u8; 80];
    inst[0] = 1; // PCM
    // DOS filename "square.wav"
    let dn = b"square.wav";
    inst[1..1 + dn.len()].copy_from_slice(dn);
    // MemSeg (parapointer to sample body) — patched once sample offset is known.
    // length = 16 samples (LE u32 at 0x10).
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    // loop_start = 0, loop_end = 16, flag bit0 (loop).
    inst[0x14..0x18].copy_from_slice(&0u32.to_le_bytes());
    inst[0x18..0x1C].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64; // volume
    inst[0x1F] = 1; // flags: loop
    // C5 speed = 8363 Hz.
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    // Sample name.
    let nm = b"square wave";
    inst[0x30..0x30 + nm.len()].copy_from_slice(nm);
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);

    // Pattern body, 16-byte aligned.
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    // Pattern: 4 rows with note-triggers on channel 0, then empty rows.
    // Record layout: flags | note | inst | [vol] | [cmd info]
    // We'll use flags = 0x20 (note+inst) so channel=0, no volume/cmd.
    let mut pat_body = Vec::new();
    let notes: [u8; 4] = [0x50, 0x52, 0x54, 0x55]; // C5, D5, E5, F5 (approx)
    for &n in &notes {
        pat_body.push(0x20); // channel 0, note+inst flag
        pat_body.push(n);
        pat_body.push(1); // instrument 1
        pat_body.push(0); // row terminator
    }
    // Fill remaining 60 rows with just terminators.
    pat_body.resize(pat_body.len() + 60, 0);
    // 2-byte length header (includes itself).
    let total_len = (2 + pat_body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&pat_body);

    // Sample body, 16-byte aligned.
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    // 16-sample unsigned 8-bit square wave: 8 high (0xE0), 8 low (0x20).
    for i in 0..16 {
        out.push(if i < 8 { 0xE0 } else { 0x20 });
    }

    // Patch instrument memseg with sample parapointer.
    // memseg: hi at 0x0D, lo at 0x0E..0x10 (LE).
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());

    // Patch parapointer tables.
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());

    let layout = SynthLayout {
        inst_off,
        pat_off,
        sample_off,
    };
    (out, layout)
}

#[allow(dead_code)]
struct SynthLayout {
    inst_off: usize,
    pat_off: usize,
    sample_off: usize,
}

#[test]
fn header_parses() {
    let (bytes, _) = build_synth_s3m();
    let h = parse_header(&bytes).unwrap();
    assert_eq!(h.song_name, "SYNTH-TEST");
    assert_eq!(h.ord_num, 2);
    assert_eq!(h.ins_num, 1);
    assert_eq!(h.pat_num, 1);
    assert_eq!(h.initial_speed, 6);
    assert_eq!(h.initial_tempo, 125);
    assert_eq!(h.global_volume, 64);
    assert!(h.stereo);
    assert_eq!(h.enabled_channels, 4);
    assert_eq!(h.instruments.len(), 1);
    assert_eq!(h.instruments[0].kind, 1);
    assert_eq!(h.instruments[0].length, 16);
    assert_eq!(h.instruments[0].c5_speed, 8363);
    assert_eq!(h.instruments[0].name, "square wave");
    assert_eq!(h.instruments[0].tag, *b"SCRS");
}

#[test]
fn samples_and_patterns_parse() {
    let (bytes, _) = build_synth_s3m();
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].pcm.len(), 16);
    // First half should be strongly positive (0xE0 = 224, - 128 = 96, *256 ≈ 24576).
    assert!(samples[0].pcm[0] > 10_000);
    // Second half should be strongly negative.
    assert!(samples[0].pcm[8] < -10_000);

    let patterns = unpack_all(&h, &bytes);
    assert_eq!(patterns.len(), 1);
    assert_eq!(patterns[0].rows.len(), 64);
    // First four rows trigger a note on channel 0.
    for row in &patterns[0].rows[..4] {
        assert_ne!(row[0].note, 0xFF);
        assert_eq!(row[0].instrument, 1);
    }
}

#[test]
fn container_roundtrip_and_metadata() {
    use std::io::Cursor;

    let (bytes, _) = build_synth_s3m();
    let mut registries_containers = ContainerRegistry::new();
    oxideav_s3m::register_containers(&mut registries_containers);

    // Open via the registry by format name.
    let cur = Box::new(Cursor::new(bytes.clone()));
    let mut demux = registries_containers
        .open_demuxer("s3m", cur, &oxideav_core::NullCodecResolver)
        .expect("demuxer opens synthetic s3m");

    let md = demux.metadata();
    assert!(md.iter().any(|(k, _)| k == "title"));
    assert!(md.iter().any(|(k, _)| k == "sample"));
    assert!(md.iter().any(|(k, _)| k == "extra_info"));
    assert!(demux.duration_micros().unwrap_or(0) > 0);

    let pkt = demux.next_packet().unwrap();
    assert!(pkt.data.len() > 0x60);
    // Second next_packet must be Eof.
    matches!(demux.next_packet(), Err(Error::Eof));
}

#[test]
fn decoder_emits_nonsilent_pcm() {
    let (bytes, _) = build_synth_s3m();

    let mut codec_reg = CodecRegistry::new();
    decoder::register(&mut codec_reg);

    let params = CodecParameters::audio(CodecId::new("s3m"));
    let mut dec = codec_reg.first_decoder(&params).expect("build s3m decoder");

    let tb = TimeBase::new(1, OUTPUT_SAMPLE_RATE as i64);
    let pkt = Packet::new(0, tb, bytes);
    dec.send_packet(&pkt).unwrap();

    let mut total_samples = 0u64;
    let mut total_nonzero = 0u64;
    loop {
        match dec.receive_frame() {
            Ok(Frame::Audio(a)) => {
                total_samples += a.samples as u64;
                for chunk in a.data[0].as_chunks::<2>().0 {
                    let s = i16::from_le_bytes(*chunk);
                    if s != 0 {
                        total_nonzero += 1;
                    }
                }
            }
            Ok(_) => unreachable!("S3M emits audio only"),
            Err(Error::Eof) => break,
            Err(e) => panic!("unexpected decode error: {e:?}"),
        }
    }
    assert!(
        total_samples > 1000,
        "expected substantial sample output, got {total_samples}"
    );
    assert!(
        total_nonzero > 100,
        "expected non-silent PCM, got {total_nonzero} non-zero samples"
    );

    // Expected duration: 64 rows × 6 ticks/row × (44100 * 2.5 / 125) =
    // 64 × 6 × 882 = 338688 frames.
    // Tolerate a small ± drift due to integer rounding in samples_per_tick.
    assert!(
        (300_000..400_000).contains(&total_samples),
        "total frames {} out of expected window",
        total_samples
    );
}

/// Smoke-test `Axx` (set speed): speed=12 should roughly double the
/// pattern's wall time compared to default speed=6. We build a variant
/// where the pattern's first row carries command A with info=12.
#[test]
fn effect_axx_doubles_runtime() {
    let bytes_fast = build_synth_s3m().0; // default speed=6
    let bytes_slow = build_synth_s3m_with_axx(12);

    let fast = total_frames_for(&bytes_fast);
    let slow = total_frames_for(&bytes_slow);
    // speed=12 means twice as many ticks per row → ~2x sample count.
    // Allow +/- 15% tolerance.
    let ratio = slow as f32 / fast as f32;
    assert!(
        (1.7..2.3).contains(&ratio),
        "expected ~2x runtime for double-speed (got ratio {:.2}; fast={fast}, slow={slow})",
        ratio
    );
}

fn total_frames_for(bytes: &[u8]) -> u64 {
    let mut codec_reg = CodecRegistry::new();
    decoder::register(&mut codec_reg);
    let params = CodecParameters::audio(CodecId::new("s3m"));
    let mut dec = codec_reg.first_decoder(&params).unwrap();
    let tb = TimeBase::new(1, OUTPUT_SAMPLE_RATE as i64);
    let pkt = Packet::new(0, tb, bytes.to_vec());
    dec.send_packet(&pkt).unwrap();

    let mut total = 0u64;
    loop {
        match dec.receive_frame() {
            Ok(Frame::Audio(a)) => total += a.samples as u64,
            Ok(_) => unreachable!(),
            Err(Error::Eof) => break,
            Err(e) => panic!("decode error: {e:?}"),
        }
    }
    total
}

/// Variant of `build_synth_s3m` that adds an Axx (set speed) effect on
/// row 0 channel 0 — the rest of the song plays at the new speed.
fn build_synth_s3m_with_axx(new_speed: u8) -> Vec<u8> {
    // Rebuild the synthetic module from scratch but swap the pattern body
    // to include an Axx on the very first row.
    let mut out = vec![0u8; 0x60];
    let name = b"SYNTH-AXX";
    out[..name.len()].copy_from_slice(name);
    out[0x1C] = 0x1A;
    out[0x1D] = 0x10;
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    out[0x30] = 64;
    out[0x31] = 6;
    out[0x32] = 125;
    out[0x33] = 0x30 | 0x80;
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = if i < 4 { i as u8 } else { 0xFF };
    }
    out.extend_from_slice(&[0, 0xFF]);
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    let inst_parapointer = (inst_off >> 4) as u16;
    let mut inst = vec![0u8; 80];
    inst[0] = 1;
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    inst[0x18..0x1C].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64;
    inst[0x1F] = 1;
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    // Row 0: channel 0 with note+inst AND command Axx.
    // flags = 0x20 (note+inst) | 0x80 (cmd+info) = 0xA0
    let mut pat_body: Vec<u8> = vec![
        0xA0, 0x50, // C-5
        1, 1, // command A (speed)
        new_speed, 0, // end row 0
    ];
    // Rows 1..=3: just triggers.
    for n in [0x52u8, 0x54, 0x55] {
        pat_body.extend_from_slice(&[0x20, n, 1, 0]);
    }
    pat_body.resize(pat_body.len() + 60, 0);
    let total_len = (2 + pat_body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&pat_body);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    for i in 0..16 {
        out.push(if i < 8 { 0xE0 } else { 0x20 });
    }
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());
    out
}

/// Shared builder parameterised by the pattern body. Everything else
/// matches `build_synth_s3m` except we write whatever `pat_body` the
/// caller provides.
fn build_synth_with_pattern(pat_body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![0u8; 0x60];
    let name = b"SYNTH-EXT";
    out[..name.len()].copy_from_slice(name);
    out[0x1C] = 0x1A;
    out[0x1D] = 0x10;
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    out[0x30] = 64;
    out[0x31] = 6;
    out[0x32] = 125;
    out[0x33] = 0x30 | 0x80;
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = if i < 4 { i as u8 } else { 0xFF };
    }
    out.extend_from_slice(&[0, 0xFF]);
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    let inst_parapointer = (inst_off >> 4) as u16;
    let mut inst = vec![0u8; 80];
    inst[0] = 1;
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    // Loop end = 16, flag bit 0 set — loop the square wave so the note
    // holds across many ticks rather than cutting after one pass.
    inst[0x18..0x1C].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64;
    inst[0x1F] = 1;
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    let mut body = pat_body;
    // Pad the body out to cover 64 rows of terminators, so we don't
    // walk off the end.
    body.resize(body.len() + 128, 0);
    let total_len = (2 + body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    // 16-sample unsigned 8-bit square wave.
    for i in 0..16 {
        out.push(if i < 8 { 0xE0 } else { 0x20 });
    }
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());
    out
}

/// Render a module and return every stereo frame as (left, right) i16 pairs.
fn render_all(bytes: &[u8]) -> Vec<(i16, i16)> {
    let mut codec_reg = CodecRegistry::new();
    decoder::register(&mut codec_reg);
    let params = CodecParameters::audio(CodecId::new("s3m"));
    let mut dec = codec_reg.first_decoder(&params).unwrap();
    let tb = TimeBase::new(1, OUTPUT_SAMPLE_RATE as i64);
    let pkt = Packet::new(0, tb, bytes.to_vec());
    dec.send_packet(&pkt).unwrap();
    let mut out = Vec::new();
    loop {
        match dec.receive_frame() {
            Ok(Frame::Audio(a)) => {
                for pair in a.data[0].as_chunks::<4>().0 {
                    let l = i16::from_le_bytes([pair[0], pair[1]]);
                    let r = i16::from_le_bytes([pair[2], pair[3]]);
                    out.push((l, r));
                }
            }
            Ok(_) => unreachable!(),
            Err(Error::Eof) => break,
            Err(e) => panic!("decode error: {e:?}"),
        }
    }
    out
}

/// SC01 — note cut at tick 1. After the first tick (~882 samples), the
/// channel's volume is forced to 0 so every remaining frame of the row
/// (and onwards, since the cell doesn't retrigger) must be silent.
#[test]
fn effect_scx_silences_after_tick() {
    // Row 0: channel 0, flags = 0x20|0x80 (note+inst + cmd), note C-5,
    // instrument 1, command S (19), info 0xC1 (SC01 = cut on tick 1).
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + instrument
        19, 0xC1, // cmd S, info 0xC1 -> SC01
        0,    // row 0 terminator
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let frames = render_all(&bytes);
    assert!(!frames.is_empty(), "decoder produced no frames");

    // samples-per-tick at 44100Hz / 125bpm is 882. One tick of audible
    // output is expected, then silence from tick 1 onward.
    let spt = 882usize;
    // Tick 0 should contain non-zero samples.
    let tick0_nonzero = frames[..spt]
        .iter()
        .filter(|(l, r)| *l != 0 || *r != 0)
        .count();
    assert!(
        tick0_nonzero > spt / 4,
        "expected audible tick 0, got {tick0_nonzero}/{spt} non-zero"
    );

    // All frames strictly after the cut tick must be silent.
    // Skip the first two ticks to give the volume update a moment; the
    // cut fires at tick 1 and everything from tick 2 onward must be
    // perfectly silent.
    let start = 2 * spt;
    for (i, &(l, r)) in frames.iter().enumerate().skip(start) {
        assert_eq!(
            (l, r),
            (0, 0),
            "expected silence after note-cut at frame {i}, got ({l},{r})"
        );
    }
}

/// SD03 — note delay: the note fires on tick 3, not tick 0. Frames
/// before the fire tick should be silent; frames after should be
/// audible.
#[test]
fn effect_sdx_delays_trigger() {
    // Row 0: channel 0, note+inst+cmd, note C-5, instrument 1, command
    // S (19), info 0xD3 (SD03 = delay to tick 3).
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + instrument
        19, 0xD3, // SD03
        0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let frames = render_all(&bytes);
    assert!(!frames.is_empty());

    let spt = 882usize;
    // Ticks 0..=2 must be silent (note hasn't fired yet).
    let pre = &frames[..3 * spt];
    for (i, (l, r)) in pre.iter().enumerate() {
        assert_eq!(
            (*l, *r),
            (0, 0),
            "expected silence before delay fires at frame {i}, got ({l},{r})"
        );
    }
    // Tick 3 onward should be audible (within the row; after row 0 the
    // next rows are empty so the note keeps sounding since the sample
    // loops).
    let post = &frames[3 * spt..4 * spt];
    let post_nz = post.iter().filter(|(l, r)| *l != 0 || *r != 0).count();
    assert!(
        post_nz > post.len() / 4,
        "expected audible output after delay; got {post_nz}/{} non-zero",
        post.len()
    );
}

/// SB1 — pattern loop: SB0 sets loop start, SB1 loops back once. The
/// played song length should roughly double compared to a variant
/// without the loop, because the same body plays twice.
#[test]
fn effect_sbx_pattern_loop_repeats() {
    // Without loop: play 64 rows once.
    let base = build_synth_with_pattern(vec![0x20, 0x50, 1, 0]);
    // With loop: row 0 = SB0 (mark start + note C-5), row 1 = SB1 (loop back).
    //   Row 0 flags 0xA0 (note+inst + cmd), note, inst, cmd S, info 0xB0.
    //   Row 1 flags 0x80 (cmd only),        cmd S, info 0xB1.
    let mut pat = vec![
        0xA0, 0x50, 1, 19, 0xB0, 0x00, // row 0 terminator
        0x80, 19, 0xB1, 0x00, // row 1 terminator
    ];
    // Pad remainder with empty row terminators. build_synth_with_pattern
    // will add more, but we want enough to cover the pattern.
    pat.resize(pat.len() + 64, 0);
    let with_loop = build_synth_with_pattern(pat);

    let base_frames = render_all(&base).len();
    let loop_frames = render_all(&with_loop).len();
    // With SB1 loop, rows 0..=1 (2 rows) play twice instead of once, so
    // the total pattern ticks = 2*6 + 64*6 = 12 + 384 = 396 vs. 64*6 =
    // 384 without looping. Rather than a tight ratio, assert the loop
    // variant is strictly longer than the base.
    assert!(
        loop_frames > base_frames,
        "pattern loop did not extend playback: loop={loop_frames} base={base_frames}"
    );
    // And roughly 12 extra ticks of output — ~10k extra frames.
    let extra = loop_frames.saturating_sub(base_frames);
    assert!(
        extra >= 5_000,
        "expected pattern loop to add at least 5k frames, got {extra}"
    );
}

/// True stereo samples: a PCM body with the left block all-positive and
/// the right block all-negative, played with `S8F` (pan hard right)
/// must produce negative right-channel samples. With `S80` (pan hard
/// left) the same note must produce positive left-channel samples.
#[test]
fn stereo_sample_routes_channels_by_pan() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::samples::extract_samples;

    // Build a custom module with a stereo 8-bit instrument and two rows
    // that pan the same note hard-left then hard-right.
    let bytes = build_stereo_pan_module();

    // Sanity-check the sample decodes to two channels.
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    assert_eq!(samples.len(), 1);
    assert!(
        samples[0].pcm_right.is_some(),
        "stereo sample must decode to separate left/right buffers"
    );
    assert!(
        samples[0].pcm[0] > 5_000,
        "left channel should be strongly positive; got {}",
        samples[0].pcm[0]
    );
    assert!(
        samples[0].pcm_right.as_ref().unwrap()[0] < -5_000,
        "right channel should be strongly negative"
    );

    let frames = render_all(&bytes);
    let spt = 882usize;
    let rows = 6 * spt; // one row == speed(6) * samples_per_tick

    // Row 0 plays with pan hard left (S80). The mixer routes the
    // left-source buffer to the L output only; R must be silent.
    let row0 = &frames[..rows];
    let (r0_l_nz, r0_r_nz): (usize, usize) = row0.iter().fold((0, 0), |(l, r), (sl, sr)| {
        ((l + (*sl != 0) as usize), (r + (*sr != 0) as usize))
    });
    assert!(r0_l_nz > rows / 4, "pan-left row has no L output");
    assert_eq!(r0_r_nz, 0, "pan-left row leaked into R ({r0_r_nz} frames)");

    // Row 1 pans hard right. The right-source buffer (negative) routes
    // to the R output; L is silent.
    let row1 = &frames[rows..2 * rows];
    let (r1_l_nz, r1_r_nz): (usize, usize) = row1.iter().fold((0, 0), |(l, r), (sl, sr)| {
        ((l + (*sl != 0) as usize), (r + (*sr != 0) as usize))
    });
    assert_eq!(r1_l_nz, 0, "pan-right row leaked into L");
    assert!(r1_r_nz > rows / 4, "pan-right row has no R output");
    // Right buffer was negative, so the R output should be negative.
    let r1_first_r = row1
        .iter()
        .find(|(_, r)| *r != 0)
        .map(|(_, r)| *r)
        .unwrap_or(0);
    assert!(
        r1_first_r < 0,
        "pan-right should yield a negative R sample (stereo right buffer was negative); got {r1_first_r}"
    );
}

/// Build a module with one stereo 8-bit PCM sample whose left block is
/// fully positive and right block is fully negative, plus a pattern
/// that triggers the note twice: row 0 panned hard left (S80), row 1
/// panned hard right (S8F).
fn build_stereo_pan_module() -> Vec<u8> {
    let mut out = vec![0u8; 0x60];
    let name = b"SYNTH-STEREO";
    out[..name.len()].copy_from_slice(name);
    out[0x1C] = 0x1A;
    out[0x1D] = 0x10;
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    out[0x30] = 64;
    out[0x31] = 6;
    out[0x32] = 125;
    out[0x33] = 0x30 | 0x80;
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = if i < 4 { i as u8 } else { 0xFF };
    }
    out.extend_from_slice(&[0, 0xFF]);
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    let inst_parapointer = (inst_off >> 4) as u16;
    let mut inst = vec![0u8; 80];
    inst[0] = 1;
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    inst[0x18..0x1C].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64;
    // flags: loop | stereo (0x01 | 0x02 = 0x03)
    inst[0x1F] = 0x03;
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    // Row 0: note + inst + cmd; note C-5, inst 1, S80 (pan left).
    // Row 1: cmd only; S8F (pan right). Sample still looping from row 0.
    // Row 2: re-trigger so the pan change takes effect immediately on
    //        row 1 (the existing playback's pan is also updated, so
    //        either way the right pan wins). We keep row 1 minimal.
    let mut pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 19, 0x80, // row 0: note + S80
        0x00, // row 0 terminator
        0xA0, 0x50, 1, 19, 0x8F, // row 1: note + S8F
        0x00, // row 1 terminator
    ];
    pat_body.resize(pat_body.len() + 128, 0);
    let total_len = (2 + pat_body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&pat_body);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    // 16 frames: left block then right block (non-interleaved, per S3M).
    // Left: all 0xF0 (strongly positive after -128 bias).
    out.extend(std::iter::repeat_n(0xF0_u8, 16));
    // Right: all 0x10 (strongly negative).
    out.extend(std::iter::repeat_n(0x10_u8, 16));
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());
    out
}

/// Per-channel rendering API: `render_per_channel` emits one stereo pair
/// per S3M channel slot (32 total), so with 4 enabled channels the
/// output stride is 2 * 32 = 64 i16 per frame. Verifies:
///   - stride is a multiple of 2 * channel_count;
///   - the triggered channel (0, panned by channel-settings to the left
///     bank) produces non-silent L output;
///   - unused but enabled channels (1..=3) stay silent;
///   - disabled slots (4..=31) stay silent on both L and R.
#[test]
fn player_render_per_channel_isolates_streams() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Default synth: note triggers are on channel 0; channels 1..=3 are
    // enabled but unused by the pattern; channels 4..=31 are 0xFF
    // (disabled).
    let (bytes, _) = build_synth_s3m();
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    let n_ch = player.channel_count();
    assert_eq!(n_ch, 32, "S3M always has 32 channel slots");
    let stride = n_ch * 2;
    let frames = 8192usize;
    let mut dst = vec![0i16; frames * stride];
    let produced = player.render_per_channel(&mut dst);
    assert!(
        produced > 0,
        "per-channel render produced no frames (ended early?)"
    );
    dst.truncate(produced * stride);

    // Channel 0 (the one triggered by the pattern) sits in the left bank
    // — channel_setting == 0, pan == 0x03 — so L must be audible.
    let ch0_l_nz = dst.chunks_exact(stride).filter(|f| f[0] != 0).count();
    assert!(
        ch0_l_nz > produced / 8,
        "ch0 L expected audible, got {ch0_l_nz}/{produced} non-zero"
    );

    // Channels 1..=3 have no pattern events, so they must be silent on
    // both sides for the entire render.
    for ch in 1..4 {
        let l_off = ch * 2;
        let r_off = ch * 2 + 1;
        let l_nz = dst.chunks_exact(stride).filter(|f| f[l_off] != 0).count();
        let r_nz = dst.chunks_exact(stride).filter(|f| f[r_off] != 0).count();
        assert_eq!(
            l_nz, 0,
            "ch{ch} L should be silent (no trigger), got {l_nz} non-zero"
        );
        assert_eq!(
            r_nz, 0,
            "ch{ch} R should be silent (no trigger), got {r_nz} non-zero"
        );
    }

    // Channels 4..=31 are disabled slots — guaranteed silent.
    for ch in 4..32 {
        let l_off = ch * 2;
        let r_off = ch * 2 + 1;
        for f in dst.chunks_exact(stride) {
            assert_eq!(
                f[l_off], 0,
                "disabled ch{ch} L leaked non-zero audio: {}",
                f[l_off]
            );
            assert_eq!(
                f[r_off], 0,
                "disabled ch{ch} R leaked non-zero audio: {}",
                f[r_off]
            );
        }
    }
}

/// Sanity cross-check that the two render paths produce frames at the
/// same rate and both remain audible over an identical window.
#[test]
fn per_channel_matches_mixed_frame_rate() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    let (bytes, _) = build_synth_s3m();

    // Render mixed.
    let h1 = parse_header(&bytes).unwrap();
    let s1 = extract_samples(&h1, &bytes);
    let p1 = unpack_all(&h1, &bytes);
    let mut mixed_player = PlayerState::new(&h1, s1, p1, OUTPUT_SAMPLE_RATE);
    let frames = 8192usize;
    let mut mixed = vec![0i16; frames * 2];
    let mixed_n = mixed_player.render(&mut mixed);

    // Render per-channel from a fresh player on the same song.
    let h2 = parse_header(&bytes).unwrap();
    let s2 = extract_samples(&h2, &bytes);
    let p2 = unpack_all(&h2, &bytes);
    let mut pc_player = PlayerState::new(&h2, s2, p2, OUTPUT_SAMPLE_RATE);
    let n_ch = pc_player.channel_count();
    let stride = n_ch * 2;
    let mut pc = vec![0i16; frames * stride];
    let pc_n = pc_player.render_per_channel(&mut pc);

    assert_eq!(
        mixed_n, pc_n,
        "mixed and per-channel should emit same frame count"
    );

    // Both should have some audible output over the window.
    let mixed_nz = mixed[..mixed_n * 2].iter().filter(|&&s| s != 0).count();
    let pc_any_nz = pc[..pc_n * stride].iter().filter(|&&s| s != 0).count();
    assert!(mixed_nz > 100, "mixed path silent: {mixed_nz} non-zero");
    assert!(
        pc_any_nz > 100,
        "per-channel path silent: {pc_any_nz} non-zero"
    );
}

/// Register the `s3m_multichannel` codec id and make sure a decoder
/// created through the registry emits frames whose channel count is
/// 2 * 32 (full stride per S3M channel slot).
#[test]
fn decoder_multichannel_emits_32_stereo_streams() {
    let (bytes, _) = build_synth_s3m();

    let mut codec_reg = CodecRegistry::new();
    decoder::register(&mut codec_reg);

    let params = CodecParameters::audio(CodecId::new(oxideav_s3m::CODEC_ID_MULTICHANNEL));
    let mut dec = codec_reg
        .first_decoder(&params)
        .expect("build s3m_multichannel decoder");

    let tb = TimeBase::new(1, OUTPUT_SAMPLE_RATE as i64);
    let pkt = Packet::new(0, tb, bytes);
    dec.send_packet(&pkt).unwrap();

    let frame = dec.receive_frame().expect("first frame");
    match frame {
        Frame::Audio(a) => {
            // Bytes = samples * channels * 2 (i16); 2*32 interleaved channels.
            assert_eq!(a.data[0].len(), a.samples as usize * 64 * 2);
        }
        _ => panic!("expected audio frame"),
    }

    // Drain without error.
    loop {
        match dec.receive_frame() {
            Ok(_) => {}
            Err(Error::Eof) => break,
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
}

// ---------------------------------------------------------------------
//   Round-75: extended effect coverage (I, U, SE, S1, S2, S3, S4, fine
//   slides, SC0). Each test builds a minimal pattern that exercises the
//   effect in isolation and asserts a measurable consequence on the
//   rendered PCM via the public `PlayerState` API where convenient.
// ---------------------------------------------------------------------

/// SCx with x=0: per spec ("note will be cut in x number of frames") an
/// SC0 cuts immediately at tick 0. Our row should be silent end-to-end
/// because the volume is zeroed before any sample is rendered.
#[test]
fn effect_sc0_is_ignored_per_st3_spec() {
    // Per the multimedia.cx behavioural reference §SCx: "If the argument
    // is 0, the effect is ignored." An SC0 must therefore NOT silence
    // the channel — the note plays normally for the full row.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + instrument
        19, 0xC0, // S, info 0xC0 -> SC0
        0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let frames = render_all(&bytes);
    let spt = 882usize;
    // Row 0 should contain at least some audible output (not solid zero).
    let row0 = &frames[..6 * spt];
    let any_audible = row0.iter().any(|&(l, r)| l != 0 || r != 0);
    assert!(
        any_audible,
        "SC0 should be ignored — channel must remain audible across row 0"
    );
}

/// SEx pattern delay: a `SE2` on row 0 (which carries the note) should
/// repeat the row twice extra. The row 0 trigger then sustains for
/// (1+SE2)*speed*spt frames before the rest of the pattern plays.
/// Compare against an identical module without SE: the delayed version
/// must be strictly longer.
#[test]
fn effect_sex_pattern_delay_extends_runtime() {
    // Base: just a note trigger on row 0.
    let base = build_synth_with_pattern(vec![0x20, 0x50, 1, 0]);
    // Delayed: note + SE2 (pattern delay 2 → row 0 plays 3 times total).
    let delayed = build_synth_with_pattern(vec![
        0xA0, 0x50, 1, // note + inst
        19, 0xE2, // S, info 0xE2 -> SE2
        0,
    ]);

    let base_frames = render_all(&base).len();
    let delayed_frames = render_all(&delayed).len();
    let extra = delayed_frames.saturating_sub(base_frames);
    // SE2 adds 2 extra repeats of row 0: 2 * speed(6) * samples_per_tick(882)
    // = 10584 frames. Allow ±15% wiggle for boundary effects.
    let expected = 2 * 6 * 882;
    let lo = (expected as f32 * 0.85) as usize;
    let hi = (expected as f32 * 1.15) as usize;
    assert!(
        (lo..=hi).contains(&extra),
        "SE2 should add ~{expected} frames; got {extra} (base={base_frames}, delayed={delayed_frames})"
    );
}

/// Ixy tremor (I22 = on 3 ticks, off 3 ticks): over the row the channel
/// volume should toggle between audible and silent in 3-tick stripes.
/// At speed=6 and 882 spt, the row layout is ticks 0..=5 → first 3
/// ticks audible, next 3 silent. We sample at tick midpoints to avoid
/// boundary noise.
#[test]
fn effect_ixy_tremor_alternates_volume() {
    // Row 0: note + I22 (cmd 9, info 0x22). I = 9.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + inst
        9, 0x22, // command I, info 0x22
        0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let frames = render_all(&bytes);
    let spt = 882usize;
    // Sample inside ticks 0..=5 (mid-tick) — tick 0 may have an arming
    // gap, but ticks 1..=2 should be audible and 3..=5 silent.
    let mid = |t: usize| t * spt + spt / 2;
    for t in [1usize, 2] {
        let (l, r) = frames[mid(t)];
        assert!(
            l != 0 || r != 0,
            "tremor on-phase tick {t} should be audible, got ({l},{r})"
        );
    }
    for t in [3usize, 4, 5] {
        let (l, r) = frames[mid(t)];
        assert_eq!(
            (l, r),
            (0, 0),
            "tremor off-phase tick {t} should be silent, got ({l},{r})"
        );
    }
}

/// Uxy fine vibrato: should modulate the playback rate (so sample_pos
/// moves at a slightly perturbed pace) but with much smaller deviation
/// than Hxy. We just check the channel is audible and frequency drifts
/// across ticks without going silent.
#[test]
fn effect_uxy_fine_vibrato_keeps_audio_alive() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + U82 (cmd 21, info 0x82) → speed 8, depth 2.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + inst
        21, 0x82, 0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Drive the player past a few ticks worth of frames and watch
    // channel 0's frequency change between ticks.
    let mut buf = vec![0i16; 2 * 882];
    // Tick 0 (note trigger): record the base frequency.
    player.render(&mut buf);
    let f0 = player.channels[0].frequency;
    assert!(f0 > 0.0, "U-effect channel should be playing");

    // Render a second tick where U's per-tick handler will perturb freq.
    player.render(&mut buf);
    let f1 = player.channels[0].frequency;
    assert!(f1 > 0.0, "U-effect must not silence the channel");
    // The fine vibrato delta is small but non-zero on tick 1; |Δf|
    // should be < ~5% of base for a depth-2 U command.
    let drift = (f1 - f0).abs() / f0;
    assert!(
        drift < 0.05,
        "fine vibrato drift unexpectedly large: {drift} (f0={f0}, f1={f1})"
    );
}

/// S2x finetune: after S28 the running note plays at the spec C4Spd of
/// 8363 Hz (the "no finetune" entry). After S20 it switches to 7895 Hz,
/// so the playback frequency drops by ~5.6%.
#[test]
fn effect_s2x_finetune_changes_playback_rate() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note C-5 + S20 (cmd 19, info 0x20).
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + inst
        19, 0x20, 0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    let mut buf = vec![0i16; 2 * 64];
    player.render(&mut buf);
    let freq = player.channels[0].frequency;
    // Note 0x50 (one octave above C-5) with the S20-selected C2SPD of
    // 7895 Hz. Per the FireLight tutorial §4.1 the playback path uses the
    // canonical period table with *integer* period truncation:
    //   period = 8363 * PERIOD_TABLE[60] / 7895
    //          = 8363 * 856   / 7895 = 7158728 / 7895 = 906 (truncated)
    //   freq   = 14317456 / 906 ≈ 15803 Hz
    // The equal-tempered approximation this test used to assert (15790)
    // skipped the integer-period truncation that real ST3 performs, so a
    // real ST3 plays this note ~13 Hz sharp of the idealised ratio. Allow
    // ±5 Hz around the spec-accurate value.
    let clock = oxideav_s3m::player::AMIGA_CLOCK_HZ as f64;
    let period = (8363.0f64 * 856.0 / 7895.0).floor();
    let expected = (clock / period) as f32;
    assert!(
        (freq - expected).abs() < 5.0,
        "S20 finetune should set freq to ~{expected}; got {freq}"
    );
}

/// Jxy arpeggio resolves each leg through the canonical period table by
/// adding the semitone parameter to the note *index* (FireLight §5.1
/// step 9 + §6.10), not by an equal-tempered frequency multiply. Note
/// 0x50 (octave-5 C, period table index 60) with J04 should, on the
/// tick that adds 4 semitones, jump to index 64 (octave-5 E, period
/// 678) → 14317456 / 678 Hz. C2SPD is 8363, so the period equals the
/// raw table entry.
#[test]
fn effect_jxy_arpeggio_uses_period_table_note_index() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::{AMIGA_CLOCK_HZ, PERIOD_TABLE, PlayerState};
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note 0x50 + J47 (cmd 10 = J, info 0x47). x = 4, y = 7.
    // Speed default 6, so the row spans 6 ticks and tick%3 cycles
    // 0,1,2,0,1,2: the "+x" (=4 semitone) leg lands on tick 1, the
    // "+y" (=7 semitone) leg on tick 2.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 10, 0x47, // row 0: note + J47
        0x00,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Render exactly one tick (the engine advances a tick per render
    // One render call advances exactly one tick (882 frames at 125 bpm,
    // 44.1 kHz). Walk the first three ticks (0, 1, 2 → base, +4, +7).
    let frames_per_tick = OUTPUT_SAMPLE_RATE as usize / (125 * 2 / 5);
    let mut buf = vec![0i16; 2 * frames_per_tick];

    // tick 0: base note (index 60, octave-5 C).
    player.render(&mut buf);
    let base = player.channels[0].frequency;
    let base_expected = AMIGA_CLOCK_HZ as f32 / PERIOD_TABLE[60] as f32;
    assert!(
        (base - base_expected).abs() < 1.0,
        "tick-0 arpeggio leg should be the base note {base_expected}; got {base}"
    );

    // tick 1: +4 semitones (x) → index 64 (octave-5 E, period 678).
    player.render(&mut buf);
    let plus4 = player.channels[0].frequency;
    let plus4_expected = AMIGA_CLOCK_HZ as f32 / PERIOD_TABLE[64] as f32;
    assert!(
        (plus4 - plus4_expected).abs() < 1.0,
        "tick-1 arpeggio leg should be note+4 = {plus4_expected}; got {plus4}"
    );

    // tick 2: +7 semitones (y) → index 67 (octave-5 G, period 570).
    player.render(&mut buf);
    let plus7 = player.channels[0].frequency;
    let plus7_expected = AMIGA_CLOCK_HZ as f32 / PERIOD_TABLE[67] as f32;
    assert!(
        (plus7 - plus7_expected).abs() < 1.0,
        "tick-2 arpeggio leg should be note+7 = {plus7_expected}; got {plus7}"
    );
}

/// DFy fine vol slide down (DF4): at tick 0 the volume drops by 4 once
/// and then stays put. The synth instrument's default volume is 64 in
/// the file but the multimedia.cx §Playback Notes "peak at 63" rule
/// pins it to 63 on load, so after DF4 the channel sits at 63-4=59.
#[test]
fn effect_dfy_fine_vol_slide_down() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + DF4. D=4, info=0xF4.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + inst (resets vol to inst default 64 → clamp 63)
        4, 0xF4, // cmd D info 0xF4 → DF4 fine down by 4
        0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    let mut buf = vec![0i16; 2 * 64];
    player.render(&mut buf); // drive past tick 0
    assert_eq!(
        player.channels[0].volume, 59,
        "DF4 should subtract 4 from the PCM-clamped vol 63 at tick 0"
    );

    // Subsequent ticks must not slide further (fine = tick-0 only).
    for _ in 0..5 {
        let mut more = vec![0i16; 2 * 882];
        player.render(&mut more);
    }
    assert_eq!(
        player.channels[0].volume, 59,
        "DF4 should not slide on later ticks"
    );
}

/// EFx fine pitch slide down: tick-0 only. EF2 drops pitch by ~2/768
/// of an octave at tick 0 and then stays put.
#[test]
fn effect_efx_fine_pitch_slide() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + EF2. E = 5, info = 0xF2.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, // note + inst
        5, 0xF2, 0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    let mut buf = vec![0i16; 2 * 64];
    player.render(&mut buf);
    let f0 = player.channels[0].frequency;

    // Expected base (no slide) freq for C-5 with c5_speed=8363 at note
    // 0x50 = 8363 * 2 = 16726. After EF2: 16726 * 2^(-2/768) ≈ 16695.8.
    let expected = 16726.0 * 2.0f32.powf(-2.0 / 768.0);
    assert!(
        (f0 - expected).abs() < 1.0,
        "EF2 should bend to {expected}; got {f0}"
    );

    // Render a full second of audio. Frequency should not drift further.
    let mut more = vec![0i16; 2 * 44100];
    player.render(&mut more);
    let f1 = player.channels[0].frequency;
    assert!(
        (f1 - f0).abs() < 1.0,
        "EF2 must not slide on later ticks; f0={f0}, f1={f1}"
    );
}

/// S3x vibrato waveform: S32 (square) should produce frequency steps
/// alternating between two distinct values rather than the smooth ramp
/// you'd see with the sine default. We capture frequencies across the
/// first few ticks and assert at least one positive and one negative
/// deviation from the base.
#[test]
fn effect_s3x_square_waveform_changes_vibrato_shape() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + S32 (set vibrato waveform = square)
    // Row 1: H8F  (vibrato, speed 8 depth F = max) — runs through all ticks.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 19, 0x32, // row 0: trigger + S32
        0x00, // row 0 terminator
        0x80, 8, 0x8F, // row 1: H8F (cmd only)
        0x00, // row 1 terminator
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Walk through row 0 quickly.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);
    let base = player.channels[0].frequency;

    // Now in row 1: H8F runs per-tick. Sample frequency at the end of
    // each tick for a handful of ticks and collect signed deltas.
    let mut deltas = Vec::new();
    let tick_buf = vec![0i16; 2 * 882];
    for _ in 0..6 {
        let mut tb = tick_buf.clone();
        player.render(&mut tb);
        let f = player.channels[0].frequency;
        deltas.push(f - base);
    }
    let any_pos = deltas.iter().any(|d| *d > 0.5);
    let any_neg = deltas.iter().any(|d| *d < -0.5);
    assert!(
        any_pos && any_neg,
        "square vibrato should swing both directions; deltas={deltas:?}"
    );
}

/// Effect-memory: a row with `H00` after a prior `H82` should reuse the
/// `0x82` parameter (vibrato speed 8, depth 2) rather than acting like
/// `H00`/no-op. The multimedia.cx behavioural reference labels Hxy with
/// "%" — "Get xy from the latest nonzero effect parameter".
#[test]
fn effect_memory_hxy_recalls_prior_parameter() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + H35 (vibrato speed 3, depth 5)
    // Row 1: H00      (must reuse memory → still vibrates)
    //
    // H35 was chosen so that vibrato_pos values across ticks don't all
    // land on sine zero-crossings — speed 3 (vibrato_pos += 12 / tick)
    // avoids the multiple-of-32 issue that H82 would hit.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 8, 0x35, // row 0: trigger + H35
        0x00, // end row 0
        0x80, 8, 0x00, // row 1: H00 (cmd only)
        0x00, // end row 1
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Walk through row 0.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);

    // We're now at row 1 (H00). After memory recall the channel's stored
    // info should match the prior row's parameter 0x35.
    assert_eq!(
        player.channels[0].info, 0x35,
        "H00 must recall the latest nonzero Hxy parameter (0x35)"
    );

    // Drive a few ticks of row 1 and verify the vibrato is still active —
    // frequency must deviate from the row-1 base over consecutive ticks.
    let base = player.channels[0].frequency;
    let tick_buf = vec![0i16; 2 * 882];
    let mut moved = false;
    for _ in 0..5 {
        let mut tb = tick_buf.clone();
        player.render(&mut tb);
        if (player.channels[0].frequency - base).abs() > 0.5 {
            moved = true;
            break;
        }
    }
    assert!(
        moved,
        "H00 with memory should keep vibrating; base={base}, cur={}",
        player.channels[0].frequency
    );
}

/// Effect-memory shared between Hxy and Uxy: an `H82` followed by `U00`
/// (cmd 21, info 0) must reuse the `0x82` parameter (multimedia.cx
/// behavioural reference: "Uxy (*) — Fine vibrato. This effect shares
/// memory with Hxy.")
#[test]
fn effect_memory_uxy_shares_with_hxy() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + H82.
    // Row 1: U00 — must pick up the 0x82 from the H slot.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 8, 0x82, // row 0: trigger + H82
        0x00, // end row 0
        0x80, 21, 0x00, // row 1: U00 (cmd 21 = U)
        0x00, // end row 1
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Walk past row 0.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);

    // Now in row 1 (U00). The shared H-slot memory should have made info=0x82.
    assert_eq!(
        player.channels[0].info, 0x82,
        "U00 must recall the H-slot memory of 0x82"
    );
}

/// Effect-memory across Dxy / Exy / Fxy / Oxy etc.: a fresh `D04` on row
/// 0 sets the channel slot; a later `D00` reuses it. Verified by the
/// channel's stored `info` value after the second row.
#[test]
fn effect_memory_dxy_recalls_prior_parameter() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + D04 (slide down by 4 per tick).
    // Row 1: D00 — reuse the 0x04 stored on the D slot.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 4, 0x04, // row 0: trigger + D04
        0x00, // end row 0
        0x80, 4, 0x00, // row 1: D00 (cmd 4 = D)
        0x00, // end row 1
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Walk past row 0.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);

    assert_eq!(
        player.channels[0].info, 0x04,
        "D00 must recall the latest nonzero Dxy parameter (0x04)"
    );
}

/// DFF must be treated as "fine slide up by 15" — the multimedia.cx
/// clean-room behavioural reference enumerates this case explicitly.
/// A prior fade-down to 0 followed by DFF should bring the volume up.
#[test]
fn effect_dff_is_fine_slide_up_by_fifteen() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + DFF (D=4, info=0xFF). Initial inst volume = 64 in
    // the file, which the instrument-load path clamps to the PCM peak
    // of 63 per the multimedia.cx behavioural reference §Playback Notes
    // ("Volumes actually peak at 63, and not 64"). DFF tries to add 15 —
    // the clamp keeps the result at 63, so we assert the post-effect
    // peak rather than a naive 64.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 4, 0xFF, // row 0: trigger + DFF
        0x00,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    let mut buf = vec![0i16; 2 * 64];
    player.render(&mut buf);
    assert_eq!(
        player.channels[0].volume,
        oxideav_s3m::player::PCM_VOLUME_PEAK,
        "DFF must add 15 (clamped to the PCM peak of 63) at tick 0, not subtract"
    );
}

/// Cxx with row >= 64 (decimal) must be ignored per multimedia.cx §Cxy.
/// We send C99 (decimal 99) on row 1 — a normal player would jump to
/// row 99 of pattern 0, which is out of bounds. ST3 instead leaves the
/// pattern walking normally.
#[test]
fn effect_cxx_out_of_range_is_ignored() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + C99 (cmd 3 = C, info 0x99 = decimal 99 — invalid).
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 3, 0x99, // row 0: trigger + C99
        0x00,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Drive past row 0; player must advance to row 1 (not jump elsewhere).
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);
    assert_eq!(
        player.row, 1,
        "C99 (decimal 99 = out-of-range) must be ignored; expected row 1"
    );
    assert_eq!(
        player.order_index, 0,
        "Out-of-range Cxx must not advance to the next order"
    );
}

/// Dxy with both nibbles in 1..=E is a Scream Tracker quirk: per the
/// multimedia.cx behavioural reference, ST3 treats it as D0y (slide
/// *down* by y), not as a combined up+down. Sample D54 starting from
/// the PCM-peak volume (63 — the synth instrument's stored default is
/// 64, which the multimedia.cx §Playback Notes "peak at 63" rule pins
/// to 63 on the PCM path) with speed 6 (5 nonzero ticks) →
/// 63 - (5 * 4) = 43.
#[test]
fn effect_dxy_both_nibbles_nonzero_slides_down_by_y() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + D54 (cmd 4 = D, x=5, y=4). ST3 quirk → D04 behaviour.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 4, 0x54, // row 0: trigger + D54
        0x00,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Render a full row (6 ticks at speed 6). Ticks 1..=5 each apply
    // a -y=4 slide; tick 0 is the trigger/no-op for non-fine cases.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);
    // 63 - 4 * 5 = 43.
    assert_eq!(
        player.channels[0].volume, 43,
        "Dxy with both nibbles nonzero must slide DOWN by y per ST3"
    );
}

/// S3x bit-2 set (e.g. S34 = square waveform with no-reset-on-new-note)
/// must keep the vibrato phase across a subsequent note trigger.
#[test]
fn effect_s3x_bit2_preserves_vibrato_position() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + S36 (vibrato wf=square|2, no-reset bit=4 → 0x36).
    // Row 1: H82 (kick the vibrato so vibrato_pos advances)
    // Row 2: note again — vibrato_pos MUST survive the new trigger.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 19, 0x36, // row 0: trigger + S36 (square, no-reset)
        0x00, 0x80, 8, 0x82, // row 1: H82 (cmd only)
        0x00, 0x20, 0x50, 1, // row 2: re-trigger same note (no cmd)
        0x00,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Drive through rows 0 + 1 so vibrato_pos has advanced.
    let mut buf = vec![0i16; 2 * 12 * 882];
    player.render(&mut buf);
    let pos_after_row1 = player.channels[0].vibrato_pos;
    assert!(
        pos_after_row1 != 0,
        "vibrato_pos should have advanced through H82"
    );

    // Drive through tick 0 of row 2 — the trigger. With S36, the position
    // must NOT reset to zero.
    let mut tb = vec![0i16; 2 * 64];
    player.render(&mut tb);
    assert_eq!(
        player.channels[0].vibrato_pos, pos_after_row1,
        "S36 (bit 2 set) must preserve vibrato_pos across new note"
    );
}

/// Qxy retrigger volume modifier: Q92 (x=9 → +1 per retrig, y=2 → retrig
/// every 2 ticks) should *raise* the running volume in +1 steps across the
/// row. Per the multimedia.cx behavioural reference (§Qxy), the counter
/// increments every tick and fires when it reaches y=2. At speed 6 that is
/// 3 retrigs in the row, so volume climbs from its starting value.
#[test]
fn effect_qxy_volume_modifier_raises_volume() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: note + explicit volume column 32 + Q92 (cmd 17, info 0x92).
    let pat_body: Vec<u8> = vec![
        0xE0, 0x50, 1, 32, // note + inst + volume 32 (flags 0x20|0x40|0x80)
        17, 0x92, // cmd Q, info 0x92 → x=9 (+1), y=2 (every 2 ticks)
        0,
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Drive the whole row (speed 6 × 882 spt) plus a margin.
    let mut buf = vec![0i16; 2 * 6 * 882];
    player.render(&mut buf);
    // Starting volume 32, +1 on each of the 3 retrigs in the row → 35.
    assert_eq!(
        player.channels[0].volume, 35,
        "Q92 should raise volume by +1 on each of 3 retrigs (32 → 35)"
    );
}

/// Qxy persistent counter: a retrig value y that does not evenly divide the
/// speed must carry its counter into the next Qxy row rather than restarting
/// it (multimedia.cx §Qxy — the counter is global across rows). With Q03
/// (y=3) at speed 6, retrigs land at ticks 3 and 6; tick 6 is the first tick
/// of the *next* row, so the counter must persist for the cadence to hold.
#[test]
fn effect_qxy_counter_persists_across_rows() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Two rows, each Q03 with +1 volume modifier baked via x=9 → Q93.
    // Row 0 carries the note + volume 16; row 1 carries Q93 only.
    // Cell flags: bit5 (0x20)=note+inst, bit6 (0x40)=volume, bit7 (0x80)=cmd.
    let pat_body: Vec<u8> = vec![
        // Row 0: ch0, note + inst + vol 16 + Q93 → flags 0xE0.
        0xE0, 0x50, 1, 16, 17, 0x93, 0x00, // row 0 terminator
        // Row 1: ch0, command only (Q93, no note) → flags 0x80.
        0x80, 17, 0x93, 0x00, // row 1 terminator
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Render through both rows. The counter increments each tick and fires
    // at multiples of 3, carrying across the row boundary. Over 12 ticks
    // (2 rows × speed 6) it fires at ticks 3,6,9,12 → but tick 12 starts
    // row 2 (a terminator row with no Q), so 4 retrigs land in rows 0+1
    // (ticks 3,6,9 and the tick-0-of-row-1-relative count). Verify volume
    // rose monotonically and the channel is still alive.
    let mut buf = vec![0i16; 2 * 12 * 882];
    player.render(&mut buf);
    assert!(
        player.channels[0].volume > 16,
        "Q93 across two rows must raise volume above the starting 16; got {}",
        player.channels[0].volume
    );
    assert!(
        player.channels[0].active,
        "channel must remain active through the retriggers"
    );
}

/// Build a 4-channel synth with channel 1 muted (`+128` flag set in the
/// header's channel-settings byte). Channel 0 is a normal left-PCM-1
/// slot; channel 1 carries `0x81` (= disabled / muted left-PCM-2);
/// channels 2 and 3 are also active. The pattern triggers the square-wave
/// sample on channels 0 and 1 with identical notes so the mute is the
/// only observable difference between their outputs.
fn build_synth_with_muted_channel() -> Vec<u8> {
    use oxideav_s3m::header::S3M_SIGNATURE;

    let mut out = vec![0u8; 0x60];
    out[..b"SYNTH-MUTE".len()].copy_from_slice(b"SYNTH-MUTE");
    out[0x1C] = 0x1A;
    out[0x1D] = 0x10;
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    out[0x30] = 64;
    out[0x31] = 6;
    out[0x32] = 125;
    out[0x33] = 0x30 | 0x80;
    // Channel settings: 0=active(0x00), 1=muted(0x81), 2=active(0x02),
    // 3=active(0x03), rest unused.
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = match i {
            0 => 0x00,
            1 => 0x81,
            2 => 0x02,
            3 => 0x03,
            _ => 0xFF,
        };
    }
    out.extend_from_slice(&[0, 0xFF]);
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    let inst_parapointer = (inst_off >> 4) as u16;
    let mut inst = vec![0u8; 80];
    inst[0] = 1;
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    inst[0x18..0x1C].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64;
    inst[0x1F] = 1; // loop on
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    // Row 0: trigger on ch0 and ch1 with the same C-5 note + instrument 1.
    // Record format: flag byte | note | inst, terminated with 0 byte.
    // flags=0x20 (note+inst), channel index in low 5 bits.
    let pat_body: Vec<u8> = vec![
        0x20, 0x50, 1, // ch0 trigger
        0x21, 0x50, 1,    // ch1 trigger
        0x00, // row 0 terminator
    ];
    let mut body = pat_body;
    body.resize(body.len() + 128, 0);
    let total_len = (2 + body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    for i in 0..16 {
        out.push(if i < 8 { 0xE0 } else { 0x20 });
    }
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());
    out
}

/// Multichannel decode path: an S3M whose channel 1 carries the `+128`
/// disabled marker in its channel-settings byte must produce silence on
/// that channel's stereo pair, while the otherwise-identical channel 0
/// (active) emits non-zero audio.
#[test]
fn muted_channel_outputs_silent_pair_via_multichannel_decoder() {
    use oxideav_s3m::CODEC_ID_MULTICHANNEL;

    let bytes = build_synth_with_muted_channel();

    let mut codec_reg = CodecRegistry::new();
    decoder::register(&mut codec_reg);
    let params = CodecParameters::audio(CodecId::new(CODEC_ID_MULTICHANNEL));
    let mut dec = codec_reg
        .first_decoder(&params)
        .expect("build multichannel s3m decoder");
    let tb = TimeBase::new(1, OUTPUT_SAMPLE_RATE as i64);
    let pkt = Packet::new(0, tb, bytes);
    dec.send_packet(&pkt).unwrap();

    // Multichannel format emits 32 stereo pairs (64 channels) per frame.
    // We accumulate per-channel nonzero counts and confirm the muted
    // channel (1) is silent while the active twin (0) is not.
    let mut nonzero = vec![0u64; 32];
    while let Ok(Frame::Audio(a)) = dec.receive_frame() {
        // Frame layout: i16 stereo pairs for ch0..=ch31 interleaved.
        for frame_bytes in a.data[0].as_chunks::<{ 2 * 2 * 32 }>().0 {
            for (ch, pair) in frame_bytes.as_chunks::<4>().0.iter().enumerate() {
                let l = i16::from_le_bytes([pair[0], pair[1]]);
                let r = i16::from_le_bytes([pair[2], pair[3]]);
                if l != 0 || r != 0 {
                    nonzero[ch] += 1;
                }
            }
        }
    }

    assert!(
        nonzero[0] > 100,
        "active channel 0 must emit non-silent audio (got {} nonzero frames)",
        nonzero[0]
    );
    assert_eq!(
        nonzero[1], 0,
        "muted channel 1 must emit pure silence (got {} nonzero frames)",
        nonzero[1]
    );
}

/// SCx + H-command sequence: row 0 cuts the channel at tick 1, row 1
/// carries an Hxx vibrato (a documented "resume" command per
/// multimedia.cx §SCx). The mixer must be silent across the cut tick
/// and audible again starting with row 1.
#[test]
fn effect_scx_thaws_on_following_h_command() {
    // Row 0: note C-5 + instrument 1 + SC1 (cut at tick 1).
    //   flags 0xA0 (note+inst + cmd), note 0x50, inst 1, cmd S (19),
    //   info 0xC1 -> SC01.
    // Row 1: Hxx vibrato — H21 (speed=2, depth=1) on channel 0.
    //   flags 0x80 (cmd only), cmd H (8), info 0x21.
    let mut pat = vec![
        // Row 0
        0xA0, 0x50, 1, 19, 0xC1, 0x00, // row 0 terminator
        // Row 1
        0x80, 8, 0x21, 0x00, // row 1 terminator
    ];
    // Cap the pattern at exactly two rows so we don't keep rendering empty
    // rows forever; we want enough audio to measure rows 0..=2.
    pat.resize(pat.len() + 64, 0);
    let bytes = build_synth_with_pattern(pat);
    let frames = render_all(&bytes);
    assert!(!frames.is_empty(), "decoder produced no frames");

    let spt = 882usize; // samples per tick at 44100Hz / 125bpm
    let row_frames = 6 * spt; // speed=6 ticks per row

    // Tick 0 of row 0 must be audible (note plays before cut).
    let tick0_nonzero = frames[..spt]
        .iter()
        .filter(|(l, r)| *l != 0 || *r != 0)
        .count();
    assert!(
        tick0_nonzero > spt / 4,
        "row 0 tick 0 must be audible before SCx fires (got {tick0_nonzero}/{spt})"
    );

    // Row 0 ticks 1..=5 should be silent (channel is frozen).
    // Skip into tick 2 to give the cut-tick handler a moment.
    let row0_post_cut = &frames[2 * spt..row_frames];
    let post_cut_nonzero = row0_post_cut
        .iter()
        .filter(|(l, r)| *l != 0 || *r != 0)
        .count();
    assert_eq!(
        post_cut_nonzero, 0,
        "row 0 ticks 2..6 must be silent after SCx (got {post_cut_nonzero} nonzero)"
    );

    // Row 1: the Hxx command must thaw the channel. The looped square-wave
    // instrument keeps playing, with vibrato modulating the pitch. Across
    // row 1's 6 ticks (5292 frames) the output must be substantially audible.
    let row1_start = row_frames;
    let row1_end = 2 * row_frames;
    assert!(
        frames.len() >= row1_end,
        "test rendered only {} frames; need >= {} for row 1 inspection",
        frames.len(),
        row1_end
    );
    let row1 = &frames[row1_start..row1_end];
    let row1_nonzero = row1.iter().filter(|(l, r)| *l != 0 || *r != 0).count();
    assert!(
        row1_nonzero > row_frames / 4,
        "row 1 must be audible after Hxx thaws the SCx freeze (got {row1_nonzero}/{row_frames})"
    );
}

// -----------------------------------------------------------------------------
// Default-pan resolution tests — ScreamTracker-v3.20-s3m.txt
// §"Channel pan settings" + FireLight-S3M-Player-Tutorial.txt §2.8 / §2.8.1
//
// The spec defines two cases for each channel's pan resolution:
//
//   * Bit 5 of the pan byte set → low nibble is the explicit pan position (0..=15).
//   * Bit 5 clear (or no pan block) → use the spec defaults:
//       - stereo mode: 3 for left PCM slots (type 0..=7),
//                      C for right PCM slots (type 8..=15);
//       - mono mode:   7 (centre).
//
// FireLight §2.8.1 adds: in mono mode "all the panning values should be set
// to the MIDDLE, regardless of any other panning information given before".
// The mono override beats any explicit pan byte.

/// Build the minimal 0x60-byte top header used by the pan tests.
/// `stereo` controls bit 7 of the master-volume byte. The 32-byte channel
/// settings block fills with slot indices 0..=N-1 (active) and 0xFF for
/// the rest. `pan_block` is appended verbatim after the order /
/// instrument-table / pattern-table fixed area when non-empty.
fn build_pan_header_module(
    stereo: bool,
    active_channels: u8,
    pan_block: Option<&[u8; 32]>,
) -> Vec<u8> {
    let mut out = vec![0u8; 0x60];
    let name = b"SYNTH-PAN";
    out[..name.len()].copy_from_slice(name);
    out[0x1C] = 0x1A;
    out[0x1D] = 0x10;
    // 2 orders, 1 instrument, 1 pattern.
    out[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
    out[0x24..0x26].copy_from_slice(&1u16.to_le_bytes());
    out[0x28..0x2A].copy_from_slice(&0x1320u16.to_le_bytes());
    out[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(S3M_SIGNATURE);
    out[0x30] = 64;
    out[0x31] = 6;
    out[0x32] = 125;
    // Master volume — bit 7 set when stereo, clear when mono.
    out[0x33] = 0x30 | (if stereo { 0x80 } else { 0x00 });
    // d.p flag: 0xFC iff caller supplied a pan block.
    out[0x35] = if pan_block.is_some() { 0xFC } else { 0x00 };
    // Channel settings — `active_channels` distinct PCM slots (0..N-1)
    // mapped to channels 0..N-1, then 0xFF for the rest. We deliberately
    // include slots from both banks (some <8 = "left PCM", some >=8 =
    // "right PCM") so stereo defaults exercise both branches.
    for (i, c) in out[0x40..0x40 + 32].iter_mut().enumerate() {
        *c = if (i as u8) < active_channels {
            i as u8
        } else {
            0xFF
        };
    }
    // Order table (2 bytes: pattern 0, end marker).
    out.extend_from_slice(&[0, 0xFF]);
    // Instrument parapointer table (1 entry, patched later).
    let ins_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    // Pattern parapointer table (1 entry, patched later).
    let pat_pp_off = out.len();
    out.extend_from_slice(&[0, 0]);
    // Optional 32-byte pan block immediately after the pattern-pp table.
    if let Some(block) = pan_block {
        out.extend_from_slice(block);
    }
    // Pad to 16, add a stub instrument so parse_header completes.
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let inst_off = out.len();
    let inst_parapointer = (inst_off >> 4) as u16;
    let mut inst = vec![0u8; 80];
    inst[0] = 1;
    inst[0x10..0x14].copy_from_slice(&16u32.to_le_bytes());
    inst[0x1C] = 64;
    inst[0x20..0x24].copy_from_slice(&8363u32.to_le_bytes());
    inst[0x4C..0x50].copy_from_slice(b"SCRS");
    out.extend_from_slice(&inst);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let pat_off = out.len();
    let pat_parapointer = (pat_off >> 4) as u16;
    // Empty pattern body (2-byte length + 64 row terminators).
    let mut pat_body: Vec<u8> = vec![0u8; 64];
    let total_len = (2 + pat_body.len()) as u16;
    out.extend_from_slice(&total_len.to_le_bytes());
    out.append(&mut pat_body);
    while !out.len().is_multiple_of(16) {
        out.push(0);
    }
    let sample_off = out.len();
    let sample_parapointer = (sample_off >> 4) as u32;
    out.extend(std::iter::repeat_n(0x80_u8, 16));
    let mem_hi = (sample_parapointer >> 16) as u8;
    let mem_lo = (sample_parapointer & 0xFFFF) as u16;
    out[inst_off + 0x0D] = mem_hi;
    out[inst_off + 0x0E..inst_off + 0x10].copy_from_slice(&mem_lo.to_le_bytes());
    out[ins_pp_off..ins_pp_off + 2].copy_from_slice(&inst_parapointer.to_le_bytes());
    out[pat_pp_off..pat_pp_off + 2].copy_from_slice(&pat_parapointer.to_le_bytes());
    out
}

#[test]
fn pan_stereo_no_block_uses_left_or_right_bank_default() {
    // No pan block, stereo mode: each channel falls back to the spec
    // default keyed by channel-settings slot — `< 8` → 3, `>= 8` → C.
    // Slot 0xFF (unused) gets the centre value 8.
    let bytes = build_pan_header_module(true, 10, None);
    let h = parse_header(&bytes).unwrap();
    // Slots 0..=7 are configured as channel type 0..=7 → "left bank" → 3.
    for (i, &pan) in h.pans[..8].iter().enumerate() {
        assert_eq!(
            pan, 0x03,
            "stereo-no-block channel {i} (slot {}) should fall back to 0x03 (left default)",
            i
        );
    }
    // Slots 8..=9 are channel type 8..=9 → "right bank" → C.
    for (i, &pan) in h.pans[..10].iter().enumerate().skip(8) {
        assert_eq!(
            pan, 0x0C,
            "stereo-no-block channel {i} (slot {}) should fall back to 0x0C (right default)",
            i
        );
    }
    // Disabled slots (10..=31): centre value (no PCM output mapped).
    for (i, &pan) in h.pans.iter().enumerate().skip(10) {
        assert_eq!(
            pan, 0x08,
            "stereo-no-block disabled channel {i} should report centre 0x08"
        );
    }
}

#[test]
fn pan_mono_no_block_centres_every_channel_at_seven() {
    // Mono mode (master-volume bit 7 clear), no pan block: every channel
    // — active and disabled alike — must be the mono default 7 per spec.
    let bytes = build_pan_header_module(false, 10, None);
    let h = parse_header(&bytes).unwrap();
    for (i, &pan) in h.pans.iter().enumerate() {
        assert_eq!(
            pan, 0x07,
            "mono-no-block channel {i} should be centre 0x07 (got {:#x})",
            pan
        );
    }
}

#[test]
fn pan_stereo_block_bit5_clear_uses_bank_default_not_eight() {
    // Stereo mode + pan block present, with bit 5 (mask 0x20) clear on
    // every channel: the spec says we must fall back to the *bank*
    // default (3 or C) — not blindly to 8 — for each channel.
    // Pre-fix the implementation used 0x08 here.
    let block = [0u8; 32]; // bit 5 clear everywhere
    let bytes = build_pan_header_module(true, 10, Some(&block));
    let h = parse_header(&bytes).unwrap();
    for (i, &pan) in h.pans[..8].iter().enumerate() {
        assert_eq!(
            pan, 0x03,
            "stereo-block-bit5-clear channel {i} (left bank) should be 0x03"
        );
    }
    for (i, &pan) in h.pans[..10].iter().enumerate().skip(8) {
        assert_eq!(
            pan, 0x0C,
            "stereo-block-bit5-clear channel {i} (right bank) should be 0x0C"
        );
    }
}

#[test]
fn pan_stereo_block_bit5_set_honours_explicit_pan_value() {
    // Stereo mode + pan block present, with bit 5 set on every entry: the
    // low nibble is the explicit pan position and must be preserved
    // verbatim (no bank-default fallback). Use distinct values so a
    // copy-paste bug shows up.
    let mut block = [0u8; 32];
    for (i, slot) in block.iter_mut().enumerate() {
        // Bit 5 set + low nibble = (i & 0x0F).
        *slot = 0x20 | ((i as u8) & 0x0F);
    }
    let bytes = build_pan_header_module(true, 10, Some(&block));
    let h = parse_header(&bytes).unwrap();
    for (i, &pan) in h.pans.iter().enumerate() {
        assert_eq!(
            pan,
            (i as u8) & 0x0F,
            "explicit-pan channel {i} must equal the low nibble of the pan byte"
        );
    }
}

#[test]
fn pan_mono_override_beats_explicit_pan_byte() {
    // FireLight §2.8.1: in mono mode every channel pans to the centre 7,
    // *regardless of any explicit pan information specified before*. So
    // even with a pan block that sets explicit values (bit 5 set), mono
    // mode must override them all to 0x07.
    let mut block = [0u8; 32];
    for (i, slot) in block.iter_mut().enumerate() {
        // bit 5 set + low nibble = some non-centre value (alternating 0 and F).
        *slot = 0x20 | (if i & 1 == 0 { 0x00 } else { 0x0F });
    }
    let bytes = build_pan_header_module(false, 10, Some(&block));
    let h = parse_header(&bytes).unwrap();
    for (i, &pan) in h.pans.iter().enumerate() {
        assert_eq!(
            pan, 0x07,
            "mono-override channel {i} must be 0x07 (got {:#x})",
            pan
        );
    }
}

/// SAx (legacy stereo control) toggles the high bit of the parameter
/// nibble per the multimedia.cx behavioural reference §SAx:
///
///   * SA0 / SA2 → Normal panning  (L is left, R is right).
///   * SA1 / SA3 → Reversed panning (L is right, R is left).
///   * SA4..SA7  → Center panning (DC offset → centre pan slot).
///   * SA8..SAF  → No effect.
///
/// The hard side is the channel's bank, not the parameter. Channel 0 in
/// the synth header is a left-bank slot (channel-settings low nibble 0),
/// so a *reversed* SA1 must move it from its default pan 0 (hard left) to
/// pan 15 (hard right) — a genuine, observable state change.
#[test]
fn effect_sax_reversed_moves_left_bank_to_right() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Row 0: trigger + SA1 (reversed) on the left-bank channel 0.
    let pat_body: Vec<u8> = vec![
        0xA0, 0x50, 1, 19, 0xA1, // row 0: trigger + SA1
        0x00, // row 0 terminator
    ];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    assert!(
        !player.channels[0].right_bank,
        "channel 0 is a left-bank slot in the synth header"
    );

    // Drive tick 0 of row 0.
    let mut tb = vec![0i16; 2 * 64];
    player.render(&mut tb);
    assert_eq!(
        player.channels[0].pan, 15,
        "SA1 (reversed) on a left-bank channel must pan hard-right (15)"
    );
}

/// SAx full mapping on a left-bank channel. The bank-keyed semantics map
/// the 16 parameter values per multimedia.cx §SAx — normal/reversed are
/// bank-dependent, the center group lands on the centre slot, and the
/// 0x8..0xF group is a documented no-op (leaves the prior pan untouched).
#[test]
fn effect_sax_full_nibble_mapping_left_bank() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::PlayerState;
    use oxideav_s3m::samples::extract_samples;

    // Channel 0 is left-bank; its default pan is 0 (hard left). For the
    // "no effect" group (0x8..0xF) the pan must stay at that default,
    // so each case's expected value is interpreted against pan 0.
    //
    // Channel 0's resolved default pan in this stereo, no-pan-block synth
    // header is the left-bank stereo default 3 (see the pan-resolution
    // tests above), so the documented "no effect" group must leave it at 3.
    //
    // (param, expected_pan):
    //   normal   (0,2)   → left-bank hard side   = 0
    //   reversed (1,3)   → swapped hard side     = 15
    //   center   (4..7)  → centre slot           = 7
    //   no-op    (8..F)  → unchanged from default = 3
    const DEFAULT_PAN: u8 = 3;
    let cases: [(u8, u8); 16] = [
        (0x0, 0),           // normal
        (0x1, 15),          // reversed
        (0x2, 0),           // normal
        (0x3, 15),          // reversed
        (0x4, 7),           // center
        (0x5, 7),           // center
        (0x6, 7),           // center
        (0x7, 7),           // center
        (0x8, DEFAULT_PAN), // no effect
        (0x9, DEFAULT_PAN), // no effect
        (0xA, DEFAULT_PAN), // no effect
        (0xB, DEFAULT_PAN), // no effect
        (0xC, DEFAULT_PAN), // no effect
        (0xD, DEFAULT_PAN), // no effect
        (0xE, DEFAULT_PAN), // no effect
        (0xF, DEFAULT_PAN), // no effect
    ];
    for (x, expected_pan) in cases {
        let pat_body: Vec<u8> = vec![
            0xA0,
            0x50,
            1,
            19,
            0xA0 | x, // row 0: trigger + SAx
            0x00,
        ];
        let bytes = build_synth_with_pattern(pat_body);
        let h = parse_header(&bytes).unwrap();
        let samples = extract_samples(&h, &bytes);
        let patterns = unpack_all(&h, &bytes);
        let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

        let mut tb = vec![0i16; 2 * 64];
        player.render(&mut tb);
        assert_eq!(
            player.channels[0].pan, expected_pan,
            "SA{x:X} on a left-bank channel must map to pan {expected_pan} \
             (multimedia.cx §SAx)"
        );
    }
}

/// PCM volume peak rule (multimedia.cx §Playback Notes):
/// "Volumes actually peak at 63, and not 64. Setting the volume to 64 will
/// actually make it go to 63."
///
/// Each path that writes a fresh value into the channel's active volume
/// must funnel through the [`clamp_pcm_volume`](
/// oxideav_s3m::player::clamp_pcm_volume) helper. This test exercises the
/// three independent entry points — instrument default load (via a note
/// trigger), explicit volume column (via a row carrying `..|V40|..`), and
/// the `DF0` (slide-up-by-15 on all ticks) effect — and asserts none of
/// them ever leave the channel above the documented 63 ceiling.
#[test]
fn pcm_volume_peak_is_63_not_64() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::{PCM_VOLUME_PEAK, PlayerState};
    use oxideav_s3m::samples::extract_samples;

    assert_eq!(
        PCM_VOLUME_PEAK, 63,
        "the multimedia.cx-referenced PCM peak is 63"
    );

    // (a) Instrument default load — synth inst stores volume=64 in the
    // file; the load path must clamp to 63 on the active channel.
    {
        let pat_body: Vec<u8> = vec![
            0x20, 0x50, 1, // note + inst (no volume column, no effect)
            0,
        ];
        let bytes = build_synth_with_pattern(pat_body);
        let h = parse_header(&bytes).unwrap();
        let samples = extract_samples(&h, &bytes);
        let patterns = unpack_all(&h, &bytes);
        let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

        // Drive tick 0 only — the instrument default volume is loaded
        // there.
        let mut buf = vec![0i16; 2 * 64];
        player.render(&mut buf);
        assert_eq!(
            player.channels[0].volume, PCM_VOLUME_PEAK,
            "instrument default of 64 must clamp to PCM_VOLUME_PEAK on trigger"
        );
    }

    // (b) Explicit volume column V40 (decimal 64 in ST3 storage) on a row
    // that does NOT also retrigger the instrument — must still clamp to 63.
    {
        // Row 0: trigger note with inst (no volume column on this row, so
        // the inst default 64 lands → clamped to 63).
        // Row 1: ch0 + explicit volume 64 (V40 in tracker UI = 64 in raw
        // pattern byte), no command. flags = 0x40 (volume only).
        let pat_body: Vec<u8> = vec![
            0x20, 0x50, 1, 0, // row 0 terminator
            0x40, 64, 0, // row 1: volume=64 + terminator
        ];
        let bytes = build_synth_with_pattern(pat_body);
        let h = parse_header(&bytes).unwrap();
        let samples = extract_samples(&h, &bytes);
        let patterns = unpack_all(&h, &bytes);
        let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

        // Drive two full rows (2 * speed * spt).
        let mut buf = vec![0i16; 2 * 12 * 882];
        player.render(&mut buf);
        assert_eq!(
            player.channels[0].volume, PCM_VOLUME_PEAK,
            "explicit volume column 64 must clamp to PCM_VOLUME_PEAK"
        );
    }

    // (c) DF0 (slide-up-by-15-on-all-ticks). Starting from the clamped
    // default 63, any add-leg of the volume-slide ladder must stay
    // pinned at 63 — never overshoot to 78 or wrap to 64. We exercise
    // the per-tick `apply_dxy` add path by letting DF0 fire across a
    // full row at speed 6 (tick 0 row entry + 5 per-tick steps).
    {
        let pat_body: Vec<u8> = vec![
            0xA0, 0x50, 1, // row 0: note + inst (default vol → 63)
            4, 0xF0, // command D, info 0xF0 → DF0 slide-up-15-all-ticks
            0,
        ];
        let bytes = build_synth_with_pattern(pat_body);
        let h = parse_header(&bytes).unwrap();
        let samples = extract_samples(&h, &bytes);
        let patterns = unpack_all(&h, &bytes);
        let mut player = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

        let mut buf = vec![0i16; 2 * 6 * 882];
        player.render(&mut buf);
        assert_eq!(
            player.channels[0].volume, PCM_VOLUME_PEAK,
            "DF0 must keep the active volume pinned at the PCM peak (no overflow above 63)"
        );
    }
}

/// Mixer-side defensive read: an externally-constructed `Channel`
/// literal with `volume = 64` (e.g. test scaffolding, FFI handoff) must
/// not produce a louder mix than the documented PCM peak. The mixer
/// caps the value on read so a stray 64 sounds the same as a 63.
#[test]
fn mixer_caps_externally_supplied_volume_64_to_pcm_peak() {
    use oxideav_s3m::header::parse_header;
    use oxideav_s3m::pattern::unpack_all;
    use oxideav_s3m::player::{PCM_VOLUME_PEAK, PlayerState};
    use oxideav_s3m::samples::extract_samples;

    // Build a one-row module just to construct a valid PlayerState; we
    // then poke channels[0] directly to test the mixer cap in isolation.
    let pat_body: Vec<u8> = vec![0x20, 0x50, 1, 0];
    let bytes = build_synth_with_pattern(pat_body);
    let h = parse_header(&bytes).unwrap();
    let samples = extract_samples(&h, &bytes);
    let patterns = unpack_all(&h, &bytes);
    let mut p64 = PlayerState::new(&h, samples.clone(), patterns.clone(), OUTPUT_SAMPLE_RATE);
    let mut p63 = PlayerState::new(&h, samples, patterns, OUTPUT_SAMPLE_RATE);

    // Drive both players to the same point: render one tick at the start
    // so the channel is active with frequency / sample_pos / instrument
    // set up by the row-0 trigger.
    let mut warm = vec![0i16; 2 * 64];
    p64.render(&mut warm);
    p63.render(&mut warm);
    // Force one volume to 64 (over-the-spec), the other to 63 (peak).
    p64.channels[0].volume = 64;
    p63.channels[0].volume = PCM_VOLUME_PEAK;

    // Render the rest of the tick — both must produce bit-identical
    // output because the mixer reads `volume.min(PCM_VOLUME_PEAK)`.
    let mut buf64 = vec![0i16; 2 * 882];
    let mut buf63 = vec![0i16; 2 * 882];
    p64.render(&mut buf64);
    p63.render(&mut buf63);
    assert_eq!(
        buf64, buf63,
        "external volume=64 must mix identically to volume=63 (mixer caps on read)"
    );
}
