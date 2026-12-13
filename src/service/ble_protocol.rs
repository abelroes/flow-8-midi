//! FLOW 8 Bluetooth LE protocol: framing, reassembly and decoding.
//!
//! Every packet on the FLOW 8 characteristic is
//!
//! ```text
//! single:     [type] [0x01]  [payload...]            [checksum]
//! fragmented: [type] [count] [seq] [index] [payload...] [checksum]
//! ```
//!
//! where `checksum` is the sum of all preceding bytes of that packet (mod 256).
//! Payload fields are packed back to back: `u8`, big-endian `u16`/`u32`, one-byte
//! "fix8" encoded floats, strings as `[len][bytes]`, and consecutive boolean flags
//! packed LSB-first into shared bytes.
//!
//! Pure functions only; transport lives in `ble.rs` / `ble_win32.rs`.

use crate::model::scale::fader_pos_to_db;

// ── Command types ──────────────────────────────────────────────────────

pub const T_PAN: u8 = 0x00;
pub const T_SOLO: u8 = 0x01;
pub const T_GAIN: u8 = 0x02;
pub const T_GEQ: u8 = 0x03;
pub const T_HPF: u8 = 0x04;
pub const T_LABEL: u8 = 0x05;
pub const T_LEVEL: u8 = 0x06;
pub const T_GET_SNAPSHOT_LIST: u8 = 0x07;
pub const T_MUTE: u8 = 0x08;
pub const T_PEQ: u8 = 0x09;
pub const T_PHASE: u8 = 0x10;
pub const T_FX_SETUP: u8 = 0x11;
pub const T_COMPRESSOR: u8 = 0x13;
pub const T_LIMITER: u8 = 0x14;
pub const T_PHANTOM: u8 = 0x15;
pub const T_SNAPSHOT_LOAD: u8 = 0x20;
pub const T_METER_REQUEST: u8 = 0x21;
pub const T_METER_UPDATE: u8 = 0x22;
pub const T_SNAPSHOT_LIST: u8 = 0x27;
pub const T_FX_LOAD_PRESET: u8 = 0x31;
pub const T_HANDSHAKE_HOST: u8 = 0x35;
pub const T_HANDSHAKE_REPLY: u8 = 0x36;
pub const T_GET_MIXER_STATE: u8 = 0x37;
pub const T_MIXER_STATE: u8 = 0x38;
pub const T_HANDSHAKE_CLIENT: u8 = 0x39;
pub const T_MIDI_DUMP: u8 = 0x4B;

// ── Channel IDs ────────────────────────────────────────────────────────

/// Input channels 1, 2, 3, 4, 5/6, 7/8, USB/BT use IDs 0..=6.
pub const INPUT_COUNT: u8 = 7;
pub const ID_MON1: u8 = 0x0A;
pub const ID_MON2: u8 = 0x0B;
pub const ID_FX1: u8 = 0x0C;
pub const ID_FX2: u8 = 0x0D;
pub const ID_MAIN: u8 = 0x0F;
/// Headphone volume knob; appears as level `0x09 → 0x09`.
pub const ID_PHONES: u8 = 0x09;

/// Number of meter values carried by a meter update.
pub const METER_SLOTS: usize = 15;
/// Meters requested: inputs 1-4 (mono), 5/6, 7/8, USB/BT (stereo), then the selected
/// output (stereo). Bit 0x80 = stereo (two meter values), 0x40 = input channel.
const METER_CHANNELS: [u8; 8] = [0x40, 0x41, 0x42, 0x43, 0xC4, 0xC5, 0xC6, 0x80];
const METER_CHANNEL_ARRAY_LEN: usize = 15;

/// Bus index in `FLOW8Controller::buses` for an output/FX channel ID.
pub fn bus_index(id: u8) -> Option<usize> {
    match id {
        ID_MAIN => Some(0),
        ID_MON1 => Some(1),
        ID_MON2 => Some(2),
        ID_FX1 => Some(3),
        ID_FX2 => Some(4),
        _ => None,
    }
}

// ── Framing ────────────────────────────────────────────────────────────

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b))
}

/// Build a single (unfragmented) packet.
pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(payload.len() + 3);
    p.push(kind);
    p.push(0x01);
    p.extend_from_slice(payload);
    p.push(checksum(&p));
    p
}

/// Handshake carrying this client's 16-byte ID.
pub fn handshake(client_id: &[u8; 16]) -> Vec<u8> {
    frame(T_HANDSHAKE_CLIENT, client_id)
}

/// Request the full mixer state (answered with a fragmented 0x38).
pub fn get_mixer_state() -> Vec<u8> {
    frame(T_GET_MIXER_STATE, &[])
}

pub fn get_snapshot_list() -> Vec<u8> {
    frame(T_GET_SNAPSHOT_LIST, &[])
}

/// Make the mixer dump its state as SysEx over USB MIDI.
pub fn midi_dump_trigger() -> Vec<u8> {
    frame(T_MIDI_DUMP, &[])
}

/// Longest channel name the protocol carries (21-byte field incl. terminator).
pub const LABEL_MAX_LEN: usize = 20;

/// Keep only what a channel label can hold: printable ASCII, at most
/// [`LABEL_MAX_LEN`] characters.
pub fn sanitize_label(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(LABEL_MAX_LEN)
        .collect()
}

/// Rename an input channel. `icon` is the channel's current icon (kept unchanged).
pub fn channel_label(id: u8, icon: u16, name: &str) -> Vec<u8> {
    let name = sanitize_label(name);
    let mut payload = vec![id];
    payload.extend_from_slice(&icon.to_be_bytes());
    payload.push(name.len() as u8);
    payload.extend_from_slice(name.as_bytes());
    frame(T_LABEL, &payload)
}

/// Subscribe to meter updates for all inputs plus the given output channel (stereo).
/// The mixer then pushes a 0x22 meter update roughly every 300 ms.
pub fn meter_request(output_id: u8) -> Vec<u8> {
    let mut payload = vec![METER_CHANNELS.len() as u8];
    let mut channels = [0u8; METER_CHANNEL_ARRAY_LEN];
    channels[..METER_CHANNELS.len()].copy_from_slice(&METER_CHANNELS);
    channels[METER_CHANNELS.len() - 1] |= output_id & 0x3F;
    payload.extend_from_slice(&channels);
    frame(T_METER_REQUEST, &payload)
}

/// Collects packets and returns complete `(type, payload)` commands.
#[derive(Default)]
pub struct Reassembler {
    pending: Option<Pending>,
}

struct Pending {
    kind: u8,
    count: u8,
    seq: u8,
    next: u8,
    data: Vec<u8>,
}

impl Reassembler {
    pub fn push(&mut self, packet: &[u8]) -> Option<(u8, Vec<u8>)> {
        if packet.len() < 3 {
            return None;
        }
        let (body, sum) = packet.split_at(packet.len() - 1);
        if checksum(body) != sum[0] {
            crate::log_debug!("[BLE] Dropping packet with bad checksum: {:02X?}", packet);
            return None;
        }
        let kind = body[0];
        let count = body[1];
        if count <= 1 {
            return Some((kind, body[2..].to_vec()));
        }
        if body.len() < 4 {
            return None;
        }
        let (seq, index) = (body[2], body[3]);
        let chunk = &body[4..];

        if index == 0 {
            self.pending = Some(Pending {
                kind,
                count,
                seq,
                next: 0,
                data: Vec::new(),
            });
        }
        let p = self.pending.as_mut()?;
        if p.kind != kind || p.seq != seq || p.count != count || p.next != index {
            self.pending = None;
            return None;
        }
        p.data.extend_from_slice(chunk);
        p.next += 1;
        if p.next == p.count {
            let p = self.pending.take()?;
            return Some((p.kind, p.data));
        }
        None
    }
}

// ── fix8 encodings ─────────────────────────────────────────────────────

fn fix8_pan(b: u8) -> f32 {
    (b as i32 - 127).clamp(-127, 127) as f32 / 127.0
}

fn fix8_unit(b: u8) -> f32 {
    b as f32 / 255.0
}

fn fix8_eq_db(b: u8) -> f32 {
    (b as i32 - 127).clamp(-127, 127) as f32 / 127.0 * 15.0
}

fn fix8_gain_db(b: u8) -> f32 {
    b as f32 / 2.0 - 60.0
}

// ── Field reader ───────────────────────────────────────────────────────

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_byte: Option<u8>,
    bit_mask: u16,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_byte: None,
            bit_mask: 1,
        }
    }

    fn raw(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    /// Any non-flag field ends a run of packed flags.
    fn u8(&mut self) -> Option<u8> {
        self.bit_byte = None;
        self.raw()
    }

    fn i8(&mut self) -> Option<i8> {
        self.u8().map(|b| b as i8)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes([self.u8()?, self.u8()?, self.u8()?, self.u8()?]))
    }

    fn flag(&mut self) -> Option<bool> {
        let byte = match self.bit_byte {
            Some(b) => b,
            None => {
                let b = self.raw()?;
                self.bit_byte = Some(b);
                self.bit_mask = 1;
                b
            }
        };
        let on = byte as u16 & self.bit_mask != 0;
        self.bit_mask <<= 1;
        if self.bit_mask == 0x100 {
            self.bit_byte = None;
        }
        Some(on)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u8()? as usize;
        let bytes = self.data.get(self.pos..self.pos + len)?;
        self.pos += len;
        Some(String::from_utf8_lossy(bytes).trim().to_string())
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut out = [0u8; N];
        for b in &mut out {
            *b = self.u8()?;
        }
        Some(out)
    }

    fn end_struct(&mut self) {
        self.bit_byte = None;
    }
}

// ── Mixer state (0x38) ─────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InputState {
    pub id: u8,
    pub muted: bool,
    pub hpf_on: bool,
    pub phase: bool,
    pub phantom: bool,
    pub connected_l: bool,
    pub connected_r: bool,
    pub solo: bool,
    pub gain_db: f32,
    pub compressor: f32,
    pub hpf_hz: u16,
    pub balance: f32,
    pub peq_gain_db: [f32; 4],
    pub label: String,
    pub label_icon: u16,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutputState {
    pub id: u8,
    pub muted: bool,
    pub solo: bool,
    /// Master fader position (fader law, see [`fader_pos_to_db`]).
    pub volume: u8,
    pub pan: f32,
    pub limiter_db: f32,
    /// Send level from each input channel into this output (fader law).
    pub input_levels: [u8; 7],
    pub geq_gain_db: [f32; 9],
    pub delay: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FxState {
    pub id: u8,
    pub muted: bool,
    pub enable_main: bool,
    pub enable_mon1: bool,
    pub enable_mon2: bool,
    pub volume: u8,
    pub pan: f32,
    pub value1: u8,
    pub value2: u8,
    pub value3: u8,
    pub preset: u8,
    pub input_levels: [u8; 7],
    pub aux_levels: [u8; 2],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MixerState {
    pub inputs: Vec<InputState>,
    pub outputs: Vec<OutputState>,
    pub fx: Vec<FxState>,
    pub headphone_volume: u8,
    pub mute_inputs: bool,
    pub fx_tempo: u16,
    pub selected_output: u8,
    pub last_snapshot: i8,
}

fn read_label(r: &mut Reader) -> Option<(String, u16)> {
    let _id = r.u8()?;
    let icon = r.u16()?;
    let text = r.string()?;
    r.end_struct();
    Some((text, icon))
}

fn read_input(r: &mut Reader) -> Option<InputState> {
    let id = r.u8()?;
    let muted = r.flag()?;
    let hpf_on = r.flag()?;
    let phase = r.flag()?;
    let phantom = r.flag()?;
    let connected_l = r.flag()?;
    let connected_r = r.flag()?;
    let solo = r.flag()?;
    let _reserved = r.flag()?;
    let gain_db = fix8_gain_db(r.u8()?);
    let compressor = fix8_unit(r.u8()?);
    let hpf_hz = r.u16()?;
    let balance = fix8_pan(r.u8()?);
    let peq_gain_db = r.array::<4>()?.map(fix8_eq_db);
    let _peq_freq = [r.u16()?, r.u16()?, r.u16()?, r.u16()?];
    let _peq_q = r.array::<4>()?;
    let (label, label_icon) = read_label(r)?;
    r.end_struct();
    Some(InputState {
        id,
        muted,
        hpf_on,
        phase,
        phantom,
        connected_l,
        connected_r,
        solo,
        gain_db,
        compressor,
        hpf_hz,
        balance,
        peq_gain_db,
        label,
        label_icon,
    })
}

fn read_output(r: &mut Reader) -> Option<OutputState> {
    let id = r.u8()?;
    let muted = r.flag()?;
    let solo = r.flag()?;
    let volume = r.u8()?;
    let pan = fix8_pan(r.u8()?);
    let limiter_db = fix8_gain_db(r.u8()?);
    let input_levels = r.array::<7>()?;
    let geq_gain_db = r.array::<9>()?.map(fix8_eq_db);
    for _ in 0..9 {
        r.u16()?; // GEQ frequencies (fixed bands)
    }
    let _geq_q = r.array::<9>()?;
    let delay = r.u32()?;
    r.end_struct();
    Some(OutputState {
        id,
        muted,
        solo,
        volume,
        pan,
        limiter_db,
        input_levels,
        geq_gain_db,
        delay,
    })
}

fn read_fx(r: &mut Reader) -> Option<FxState> {
    let id = r.u8()?;
    let muted = r.flag()?;
    let enable_main = r.flag()?;
    let enable_mon1 = r.flag()?;
    let enable_mon2 = r.flag()?;
    let volume = r.u8()?;
    let pan = fix8_pan(r.u8()?);
    let value1 = r.u8()?;
    let value2 = r.u8()?;
    let value3 = r.u8()?;
    let preset = r.u8()?;
    let input_levels = r.array::<7>()?;
    let aux_levels = r.array::<2>()?;
    r.end_struct();
    Some(FxState {
        id,
        muted,
        enable_main,
        enable_mon1,
        enable_mon2,
        volume,
        pan,
        value1,
        value2,
        value3,
        preset,
        input_levels,
        aux_levels,
    })
}

pub fn parse_mixer_state(payload: &[u8]) -> Option<MixerState> {
    let mut r = Reader::new(payload);
    let mut state = MixerState::default();
    for _ in 0..7 {
        state.inputs.push(read_input(&mut r)?);
    }
    for _ in 0..3 {
        state.outputs.push(read_output(&mut r)?);
    }
    for _ in 0..2 {
        state.fx.push(read_fx(&mut r)?);
    }
    state.headphone_volume = r.u8()?;
    let _btusb = r.flag()?;
    let _phones_only = r.flag()?;
    let _foot_switch = r.flag()?;
    state.mute_inputs = r.flag()?;
    for _ in 0..9 {
        r.flag()?; // routing / pad / link settings
    }
    state.fx_tempo = r.u16()?;
    state.selected_output = r.u8()?;
    state.last_snapshot = r.i8()?;
    Some(state)
}

// ── Events ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Fader / send position: `id` = source channel, `dst` = output it feeds
    /// (`id == dst` for an output's own master fader).
    Level { id: u8, dst: u8, pos: u8 },
    Mute { id: u8, on: bool },
    Solo { id: u8, on: bool },
    Phase { id: u8, on: bool },
    Phantom { id: u8, on: bool },
    Gain { id: u8, db: f32 },
    Pan { id: u8, value: f32 },
    Compressor { id: u8, value: f32 },
    Limiter { id: u8, db: f32 },
    LowCut { id: u8, on: bool, hz: u16 },
    Peq { id: u8, band: u8, gain_db: f32 },
    Geq { id: u8, band: u8, gain_db: f32 },
    Label { id: u8, icon: u16, text: String },
    FxSetup { id: u8, value1: u8, value2: u8 },
    FxPreset { id: u8, preset: u8 },
    Meters { values: [u8; METER_SLOTS], gain_reduction: u16 },
    MixerState(Box<MixerState>),
    SnapshotList(Vec<Option<String>>),
    SnapshotLoaded(i8),
    HandshakeReply,
    Other { kind: u8, payload: Vec<u8> },
}

pub fn decode(kind: u8, payload: &[u8]) -> Option<Event> {
    let mut r = Reader::new(payload);
    let ev = match kind {
        T_LEVEL => Event::Level {
            id: r.u8()?,
            dst: r.u8()?,
            pos: r.u8()?,
        },
        T_MUTE => Event::Mute {
            id: r.u8()?,
            on: r.flag()?,
        },
        T_SOLO => Event::Solo {
            id: r.u8()?,
            on: r.flag()?,
        },
        T_PHASE => Event::Phase {
            id: r.u8()?,
            on: r.flag()?,
        },
        T_PHANTOM => Event::Phantom {
            id: r.u8()?,
            on: r.flag()?,
        },
        T_GAIN => Event::Gain {
            id: r.u8()?,
            db: fix8_gain_db(r.u8()?),
        },
        T_PAN => Event::Pan {
            id: r.u8()?,
            value: fix8_pan(r.u8()?),
        },
        T_COMPRESSOR => Event::Compressor {
            id: r.u8()?,
            value: fix8_unit(r.u8()?),
        },
        T_LIMITER => Event::Limiter {
            id: r.u8()?,
            db: fix8_gain_db(r.u8()?),
        },
        T_HPF => Event::LowCut {
            id: r.u8()?,
            on: r.flag()?,
            hz: r.u16()?,
        },
        T_PEQ | T_GEQ => {
            let id = r.u8()?;
            let band = r.u8()?;
            let _freq = r.u16()?;
            let _q = r.u8()?;
            let gain_db = fix8_eq_db(r.u8()?);
            if kind == T_PEQ {
                Event::Peq { id, band, gain_db }
            } else {
                Event::Geq { id, band, gain_db }
            }
        }
        T_LABEL => {
            let id = r.u8()?;
            let icon = r.u16()?;
            Event::Label {
                id,
                icon,
                text: r.string()?,
            }
        }
        T_FX_SETUP => Event::FxSetup {
            id: r.u8()?,
            value1: r.u8()?,
            value2: r.u8()?,
        },
        T_FX_LOAD_PRESET => Event::FxPreset {
            id: r.u8()?,
            preset: r.u8()?,
        },
        T_METER_UPDATE => Event::Meters {
            values: r.array::<METER_SLOTS>()?,
            gain_reduction: r.u16()?,
        },
        T_MIXER_STATE => Event::MixerState(Box::new(parse_mixer_state(payload)?)),
        T_SNAPSHOT_LIST => {
            let mut names = Vec::with_capacity(15);
            for _ in 0..15 {
                let s = r.string()?;
                names.push(if s.is_empty() { None } else { Some(s) });
            }
            Event::SnapshotList(names)
        }
        T_SNAPSHOT_LOAD => Event::SnapshotLoaded(r.i8()?),
        T_HANDSHAKE_REPLY => Event::HandshakeReply,
        _ => Event::Other {
            kind,
            payload: payload.to_vec(),
        },
    };
    Some(ev)
}

// ── Meters ─────────────────────────────────────────────────────────────

/// Meter slots for an input channel (0..=6): one for mono, two for stereo channels.
pub fn input_meter_slots(channel: u8) -> &'static [usize] {
    match channel {
        0 => &[0],
        1 => &[1],
        2 => &[2],
        3 => &[3],
        4 => &[4, 5],
        5 => &[6, 7],
        6 => &[8, 9],
        _ => &[],
    }
}

/// Meter slots of the metered output (left, right).
pub const OUTPUT_METER_SLOTS: [usize; 2] = [10, 11];

/// Meter value → dBFS.
pub fn meter_db(value: u8) -> f32 {
    fader_pos_to_db(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    // Captured from a FLOW 8 (firmware build 0x2DE5) after GetMixerState.
    const STATE_FRAGMENTS: [&str; 4] = [
        "38 04 01 00 00 00 D2 00 00 78 7F 7F 7F 7F 7F 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 07 44 59 4E 2D 4D 49 43 01 80 B4 00 00 14 7F 7F 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 01 00 00 00 02 80 B4 00 00 14 7F 7F 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 02 00 00 00 03 80 B4 00 00 14 7F 7F 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 03 00 00 00 04 80 78 00 00 14 7F 7F 3B",
        "38 04 01 01 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 04 00 00 00 05 80 78 00 00 14 7F 7F 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 05 00 00 00 06 80 78 00 00 14 7F 7F 7F 7F 7F 00 64 01 F4 07 D0 2E E0 00 06 06 00 06 00 00 00 0F 00 28 7F 78 00 00 00 00 00 00 BD 7F 7F 7F 7F 7F 7F 7F 7F 7F 00 3F 00 7D 00 FA 01 F4 03 E8 07 D0 0F A0 1F 40 3E 80 08 08 08 08 08 08 08 08 08 00 00 A4",
        "38 04 01 02 00 00 0A 00 00 7F 78 00 00 00 00 00 00 00 7F 7F 7F 7F 7F 7F 7F 7F 7F 00 3F 00 7D 00 FA 01 F4 03 E8 07 D0 0F A0 1F 40 3E 80 08 08 08 08 08 08 08 08 08 00 00 00 00 0B 00 00 7F 78 00 00 00 00 00 00 00 7F 7F 7F 7F 7F 7F 7F 7F 7F 00 3F 00 7D 00 FA 01 F4 03 E8 07 D0 0F A0 1F 40 3E 80 08 08 08 08 08 08 08 08 08 00 00 00 00 0C 00 7F 7F 12 00 00 00 00 00 00 00 00 00 00 00 00 4E",
        "38 04 01 03 0D 00 7F 7F 11 01 00 00 00 00 00 00 00 00 00 00 00 82 00 02 00 3C 0F FF 00 1F 4A",
    ];

    #[test]
    fn frame_matches_known_packets() {
        assert_eq!(get_mixer_state(), vec![0x37, 0x01, 0x38]);
        assert_eq!(get_snapshot_list(), vec![0x07, 0x01, 0x08]);
        assert_eq!(midi_dump_trigger(), vec![0x4B, 0x01, 0x4C]);
        assert_eq!(
            meter_request(ID_MAIN),
            hex("21 01 08 40 41 42 43 C4 C5 C6 8F 00 00 00 00 00 00 00 0E")
        );
    }

    #[test]
    fn reassembles_and_parses_mixer_state() {
        let mut r = Reassembler::default();
        let mut done = None;
        for f in STATE_FRAGMENTS {
            done = r.push(&hex(f));
        }
        let (kind, payload) = done.expect("complete state");
        assert_eq!(kind, T_MIXER_STATE);
        let s = parse_mixer_state(&payload).expect("parse");

        assert_eq!(s.inputs.len(), 7);
        assert_eq!(s.inputs[0].label, "DYN-MIC");
        assert_eq!(s.inputs[0].label_icon, 0);
        assert_eq!(s.inputs[0].gain_db, 45.0);
        assert_eq!(s.inputs[1].gain_db, 30.0);
        assert_eq!(s.inputs[1].hpf_hz, 20);
        assert_eq!(s.inputs[6].id, 6);
        assert!(s.inputs.iter().all(|c| !c.muted && !c.solo));

        assert_eq!(
            s.outputs.iter().map(|o| o.id).collect::<Vec<_>>(),
            [ID_MAIN, ID_MON1, ID_MON2]
        );
        assert_eq!(s.outputs[0].volume, 0x28);
        assert_eq!(s.outputs[0].input_levels[6], 0xBD);
        assert_eq!(s.outputs[0].limiter_db, 0.0);
        assert_eq!(s.outputs[0].pan, 0.0);

        assert_eq!(s.fx.iter().map(|f| f.id).collect::<Vec<_>>(), [ID_FX1, ID_FX2]);
        assert_eq!(s.fx[0].value1, 0x12);
        assert_eq!(s.fx[1].value2, 1);

        assert_eq!(s.headphone_volume, 0x82);
        assert_eq!(s.fx_tempo, 60);
        assert_eq!(s.selected_output, ID_MAIN);
        assert_eq!(s.last_snapshot, -1);
    }

    #[test]
    fn channel_label_round_trip() {
        let packet = channel_label(2, 0x0102, "Vocals\u{e9}\n");
        let mut r = Reassembler::default();
        let (kind, payload) = r.push(&packet).expect("valid packet");
        assert_eq!(
            decode(kind, &payload),
            Some(Event::Label {
                id: 2,
                icon: 0x0102,
                text: "Vocals".to_string()
            })
        );
        assert_eq!(sanitize_label(&"x".repeat(30)).len(), LABEL_MAX_LEN);
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut r = Reassembler::default();
        assert!(r.push(&hex("06 01 00 0F 00 17")).is_none());
        assert_eq!(
            r.push(&hex("06 01 00 0F 00 16")),
            Some((T_LEVEL, vec![0x00, 0x0F, 0x00]))
        );
    }

    #[test]
    fn decodes_live_events() {
        let mut r = Reassembler::default();
        let (k, p) = r.push(&hex("06 01 0F 0F 2B 50")).unwrap();
        assert_eq!(
            decode(k, &p),
            Some(Event::Level {
                id: ID_MAIN,
                dst: ID_MAIN,
                pos: 0x2B
            })
        );

        let (k, p) = r
            .push(&hex("22 01 6E 0A 04 09 03 05 04 0A 00 00 0D 0D BF BF BF 00 00 15"))
            .unwrap();
        match decode(k, &p) {
            Some(Event::Meters {
                values,
                gain_reduction,
            }) => {
                assert_eq!(values[0], 0x6E);
                assert_eq!(values[OUTPUT_METER_SLOTS[1]], 0x0D);
                assert_eq!(gain_reduction, 0);
            }
            other => panic!("unexpected {:?}", other),
        }

        let (k, p) = r
            .push(&hex("27 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 28"))
            .unwrap();
        assert_eq!(decode(k, &p), Some(Event::SnapshotList(vec![None; 15])));
    }

    #[test]
    fn packed_flags() {
        // mute: id 3, muted
        assert_eq!(
            decode(T_MUTE, &[3, 0x01]),
            Some(Event::Mute { id: 3, on: true })
        );
        // hpf: id 1, on, 120 Hz
        assert_eq!(
            decode(T_HPF, &[1, 0x01, 0x00, 0x78]),
            Some(Event::LowCut {
                id: 1,
                on: true,
                hz: 120
            })
        );
    }
}
