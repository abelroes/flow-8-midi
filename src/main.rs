#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod logger;
mod model;
pub mod service;
mod view;

use view::{
    device_select_page::view_device_select, eq_page::view_eq,
    fx_page::view_fx, mixer_page::view_mixer,
    nav_bar::view_nav_bar, sends_page::view_sends, settings_page::view_settings,
    snapshots_page::view_snapshots,
};
use image::load_from_memory;
use service::{ble, ble_live, ble_protocol};
use service::midi::{
    connect_input_device, connect_to_device, create_sysex_channel, list_midi_input_devices,
    list_midi_output_devices, send_cc,
};
use service::midi_mapper::match_midi_command;
use service::sysex_parser;
use model::{flow8::FLOW8Controller, message::InterfaceMessage, page::Page};

use iced::{
    widget::{column, scrollable},
    window, Element, Fill, Size, Subscription, Theme,
};

fn open_url(url: &str) {
    if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("open").arg(url).spawn();
    } else if cfg!(target_os = "windows") {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .spawn();
    } else {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn clipboard_cmd() -> &'static str {
    if cfg!(target_os = "macos") {
        "pbcopy"
    } else if cfg!(target_os = "windows") {
        "clip"
    } else {
        "xclip"
    }
}

const APPLICATION_NAME: &str = "FLOW 8 MIDI Controller";
const PREFERRED_WIDTH: f32 = 1200.0;
const PREFERRED_HEIGHT: f32 = 700.0;
const MIN_WIDTH: f32 = 800.0;
const MIN_HEIGHT: f32 = 500.0;
static ICON: &[u8] = include_bytes!("../resources/icon.ico");

fn initial_window_size() -> Size {
    let (max_w, max_h) = screen_size_override().unwrap_or_else(available_screen_size);
    Size::new(PREFERRED_WIDTH.min(max_w), PREFERRED_HEIGHT.min(max_h))
}

fn screen_size_override() -> Option<(f32, f32)> {
    let val = std::env::var("FLOW8_SCREEN").ok()?;
    let (w, h) = val.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

#[cfg(target_os = "windows")]
fn available_screen_size() -> (f32, f32) {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, pv: *mut Rect, flags: u32) -> i32;
        fn GetDpiForSystem() -> u32;
    }

    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = Rect { left: 0, top: 0, right: 0, bottom: 0 };

    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect, 0) };
    if ok != 0 {
        let dpi = unsafe { GetDpiForSystem() };
        let scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };

        let w = (rect.right - rect.left) as f32 / scale;
        let h = (rect.bottom - rect.top) as f32 / scale;

        if w > 100.0 && h > 100.0 {
            return (w - 16.0, h - 40.0);
        }
    }

    (PREFERRED_WIDTH, PREFERRED_HEIGHT)
}

#[cfg(not(target_os = "windows"))]
fn available_screen_size() -> (f32, f32) {
    (PREFERRED_WIDTH, PREFERRED_HEIGHT)
}

fn boot() -> FLOW8Controller {
    logger::init();
    let mut controller = FLOW8Controller::new();

    controller.ble_available = ble::is_ble_available();
    if controller.ble_available {
        log!("[APP] BLE adapter detected");
        controller.ble_status = ble::BleStatus::Disconnected;
    } else {
        log!("[APP] No BLE adapter — auto-sync unavailable");
    }

    try_connect_flow8(&mut controller);
    controller
}

fn theme(state: &FLOW8Controller) -> Theme {
    state.theme.clone()
}

fn main() -> iced::Result {
    let image = load_from_memory(ICON).unwrap();
    let icon = window::icon::from_rgba(image.as_bytes().to_vec(), image.width(), image.height()).unwrap();

    iced::application(boot, update, view)
        .title(APPLICATION_NAME)
        .theme(theme)
        .subscription(subscription)
        .antialiasing(true)
        .window(window::Settings {
            size: initial_window_size(),
            min_size: Some(Size::new(MIN_WIDTH, MIN_HEIGHT)),
            resizable: true,
            icon: Some(icon),
            position: window::Position::Centered,
            ..Default::default()
        })
        .run()
}

fn start_ble_connection(controller: &mut FLOW8Controller) {
    if !controller.ble_available {
        return;
    }
    if controller.ble_status == ble::BleStatus::Scanning
        || controller.ble_status == ble::BleStatus::Connecting
        || controller.ble_status == ble::BleStatus::Connected
    {
        return;
    }

    let (status_tx, status_rx) = std::sync::mpsc::channel();
    let (packet_tx, packet_rx) = std::sync::mpsc::channel();
    controller.ble_status_receiver = Some(status_rx);
    controller.ble_packet_receiver = Some(packet_rx);
    controller.ble_reassembler = Default::default();
    controller.ble_last_packet = None;
    controller.meters = Default::default();
    controller.ble_status = ble::BleStatus::Scanning;

    let conn_arc = controller.ble_connection.clone();
    std::thread::spawn(move || match ble::connect_flow8_ble(status_tx, packet_tx) {
        Ok(conn) => {
            // A live transport delivers the mixer state over BLE; otherwise fall back
            // to the SysEx dump over USB MIDI.
            let trigger_result = if conn.is_live_transport() {
                None
            } else {
                log!("[BLE] Connection established. Sending dump trigger...");
                Some(ble::send_dump_trigger(&conn))
            };
            if let Ok(mut guard) = conn_arc.lock() {
                *guard = Some(conn);
            }
            match trigger_result {
                Some(Ok(_)) => log!("[BLE] Initial dump trigger sent"),
                Some(Err(e)) => log_error!("[BLE] Initial dump trigger failed: {}", e),
                None => {}
            }
        }
        Err(e) => {
            log_error!("[BLE] Connection failed: {}", e);
        }
    });
}

fn try_connect_flow8(controller: &mut FLOW8Controller) {
    let output_devices = list_midi_output_devices();
    let flow8_output = match output_devices.iter().find(|d| d.is_flow8) {
        Some(device) => device.clone(),
        None => {
            let msg = "FLOW 8 not found. Connect it via USB and try again.";
            log!("[APP] {}", msg);
            controller.connection_error = Some(msg.to_string());
            controller.current_page = Page::DeviceSelect;
            return;
        }
    };

    log!("[APP] Connecting to \"{}\" (port {})...", flow8_output.name, flow8_output.index);
    match connect_to_device(flow8_output.index) {
        Ok(conn) => {
            controller.midi_conn = Some(conn);
            controller.connected_device_name = Some(flow8_output.name);
            controller.connection_error = None;
            controller.current_page = Page::Mixer;

            let input_devices = list_midi_input_devices();
            if let Some(input_dev) = input_devices.iter().find(|d| d.is_flow8) {
                let (sysex_tx, sysex_rx) = create_sysex_channel();
                if let Ok(input_conn) = connect_input_device(input_dev.index, sysex_tx) {
                    controller.midi_input_conn = Some(input_conn);
                    controller.sysex_receiver = Some(sysex_rx);
                    log!("[APP] SysEx channel established");
                }
            }

            start_ble_connection(controller);
        }
        Err(e) => {
            log!("[APP] Connection failed: {}", e);
            controller.connection_error = Some(e);
            controller.current_page = Page::DeviceSelect;
        }
    }
}

/// UI tick; also the rate at which live BLE updates reach the screen.
const TICK_MS: u64 = 100;

fn subscription(_controller: &FLOW8Controller) -> Subscription<InterfaceMessage> {
    iced::time::every(std::time::Duration::from_millis(TICK_MS)).map(|_| InterfaceMessage::Tick)
}

fn update(controller: &mut FLOW8Controller, message: InterfaceMessage) {
    if is_local_edit(&message) {
        controller.last_local_edit = Some(std::time::Instant::now());
    }
    match_midi_command(&message, &mut controller.midi_conn);
    update_interface(controller, message);
}

/// Messages that change a mixer parameter from this app.
fn is_local_edit(message: &InterfaceMessage) -> bool {
    use InterfaceMessage::*;
    matches!(
        message,
        Mute(..)
            | Solo(..)
            | Gain(..)
            | Level(..)
            | Balance(..)
            | LowCut(..)
            | Compressor(..)
            | EqLow(..)
            | EqLowMid(..)
            | EqHiMid(..)
            | EqHi(..)
            | SendMon1(..)
            | SendMon2(..)
            | SendFx1(..)
            | SendFx2(..)
            | BusLevel(..)
            | BusBalance(..)
            | BusLimiter(..)
            | BusNineBandEq(..)
            | FxPreset(..)
            | FxParam1(..)
            | FxParam2(..)
            | FxMute
            | ChannelNameSubmit(_)
    )
}

/// Mixer echoes of our own changes are ignored for this long.
const ECHO_SUPPRESS_MS: u128 = 400;
/// Re-request meters when none arrived for this long.
const METER_RETRY_MS: u128 = 2000;
/// A live link that stays silent this long is considered lost.
const LINK_LOST_SECS: u64 = 10;

/// Decode and apply all BLE notifications received since the last tick.
fn process_ble_packets(controller: &mut FLOW8Controller) {
    let packets: Vec<Vec<u8>> = controller
        .ble_packet_receiver
        .as_ref()
        .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
        .unwrap_or_default();
    if packets.is_empty() {
        return;
    }
    let now = std::time::Instant::now();
    if controller.ble_last_packet.is_none() {
        log!("[BLE] Live updates active");
    }
    controller.ble_last_packet = Some(now);

    let suppress_echo = controller
        .last_local_edit
        .map(|t| t.elapsed().as_millis() < ECHO_SUPPRESS_MS)
        .unwrap_or(false);

    for packet in packets {
        let Some((kind, payload)) = controller.ble_reassembler.push(&packet) else {
            continue;
        };
        let Some(event) = ble_protocol::decode(kind, &payload) else {
            log_debug!("[BLE] Could not decode 0x{:02X} ({} bytes)", kind, payload.len());
            continue;
        };
        if suppress_echo && ble_live::is_parameter_event(&event) {
            continue;
        }
        if matches!(event, ble_protocol::Event::MixerState(_)) {
            controller.last_sync_time = Some(now);
        }
        if ble_live::apply_event(controller, event) == ble_live::FollowUp::RequestState {
            controller.snapshot_resync_at = Some(now);
        }
    }
}

/// Keep meters flowing and detect a lost live link.
fn maintain_live_link(controller: &mut FLOW8Controller) {
    if controller.ble_status != ble::BleStatus::Connected {
        return;
    }
    let Some(last_packet) = controller.ble_last_packet else {
        return;
    };
    if last_packet.elapsed().as_secs() >= LINK_LOST_SECS {
        log_warn!("[BLE] No data from the FLOW 8 for {}s, link lost", LINK_LOST_SECS);
        drop_ble_connection(controller);
        return;
    }
    let meters_stale = controller
        .meters
        .updated
        .map(|t| t.elapsed().as_millis() > METER_RETRY_MS)
        .unwrap_or(true);
    let may_request = controller
        .ble_last_meter_request
        .map(|t| t.elapsed().as_millis() > METER_RETRY_MS)
        .unwrap_or(true);
    if meters_stale && may_request {
        controller.ble_last_meter_request = Some(std::time::Instant::now());
        if let Ok(guard) = controller.ble_connection.lock() {
            if let Some(conn) = guard.as_ref() {
                log_debug!("[BLE] Requesting meters");
                if let Err(e) = ble::request_meters(conn) {
                    log_warn!("[BLE] Meter request failed: {}", e);
                }
            }
        }
    }
}

fn drop_ble_connection(controller: &mut FLOW8Controller) {
    if let Ok(mut guard) = controller.ble_connection.lock() {
        if let Some(ref conn) = *guard {
            ble::disconnect(conn);
        }
        *guard = None;
    }
    controller.ble_status = ble::BleStatus::Disconnected;
    controller.ble_status_receiver = None;
    controller.ble_packet_receiver = None;
    controller.ble_last_packet = None;
    controller.meters = Default::default();
    controller.headphone_level = None;
    controller.last_sync_time = None;
    controller.mark_all_unsynced();
}

/// Refresh the whole mixer state: over BLE when the live link works, otherwise via
/// the SysEx dump over USB MIDI.
fn request_resync(controller: &FLOW8Controller) -> Option<Result<(), String>> {
    if !controller.ble_live() {
        return try_ble_dump_trigger(controller);
    }
    controller
        .ble_connection
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(ble::request_mixer_state))
}

fn try_ble_dump_trigger(controller: &FLOW8Controller) -> Option<Result<(), String>> {
    let conn_arc = controller.ble_connection.clone();
    conn_arc
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(ble::send_dump_trigger))
}

fn view(controller: &FLOW8Controller) -> Element<'_, InterfaceMessage> {
    if controller.current_page == Page::DeviceSelect {
        return view_device_select(controller);
    }

    let nav = view_nav_bar(controller);

    let page_content = match controller.current_page {
        Page::Mixer => view_mixer(controller),
        Page::Eq => view_eq(controller),
        Page::Sends => view_sends(controller),
        Page::Fx => view_fx(controller),
        Page::Snapshots => view_snapshots(controller),
        Page::Settings => view_settings(controller),
        Page::DeviceSelect => unreachable!(),
    };

    column![nav, scrollable(page_content).height(Fill)]
        .width(Fill)
        .height(Fill)
        .into()
}

const SNAPSHOT_RESYNC_DELAY_MS: u64 = 500;

fn update_interface(controller: &mut FLOW8Controller, message: InterfaceMessage) {
    match message {
        InterfaceMessage::NavigateTo(page) => {
            controller.current_page = page;
        }
        InterfaceMessage::RetryConnection => {
            log!("[APP] Retrying connection...");
            controller.connection_error = None;
            try_connect_flow8(controller);
        }
        InterfaceMessage::Disconnect => {
            log!("[APP] Disconnecting BLE...");
            drop_ble_connection(controller);
        }

        InterfaceMessage::Mute(ch, _) => {
            let c = &mut controller.channels[ch as usize];
            c.is_muted = !c.is_muted;
        }
        InterfaceMessage::Solo(ch, _) => {
            let c = &mut controller.channels[ch as usize];
            c.is_soloed = !c.is_soloed;
        }
        InterfaceMessage::Gain(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.channel_strip.gain = value;
            c.channel_strip.gain_synced = true;
        }
        InterfaceMessage::Level(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.channel_strip.level = value;
            c.channel_strip.level_synced = true;
        }
        InterfaceMessage::Balance(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.channel_strip.balance = value;
            c.channel_strip.balance_synced = true;
        }
        InterfaceMessage::LowCut(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.channel_strip.low_cut = value;
            c.channel_strip.low_cut_synced = true;
        }
        InterfaceMessage::Compressor(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.channel_strip.compressor = value;
            c.channel_strip.compressor_synced = true;
        }
        InterfaceMessage::PhantomPower(ch) => {
            let now = std::time::Instant::now();
            let c = &mut controller.channels[ch as usize];
            let is_double = c
                .phantom_last_click
                .map(|prev| now.duration_since(prev).as_millis() < 500)
                .unwrap_or(false);
            if is_double {
                c.phantom_pwr.is_on = !c.phantom_pwr.is_on;
                c.phantom_last_click = None;
                if let Some(conn) = controller.midi_conn.as_mut() {
                    send_cc(conn, ch, 12, if c.phantom_pwr.is_on { 127 } else { 0 });
                }
            } else {
                c.phantom_last_click = Some(now);
            }
        }

        InterfaceMessage::ChannelNameInput(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.name_draft = Some(ble_protocol::sanitize_label(&value));
        }
        InterfaceMessage::ChannelNameSubmit(ch) => {
            let c = &mut controller.channels[ch as usize];
            let Some(name) = c.name_draft.take() else {
                return;
            };
            if name == c.name {
                return;
            }
            let (icon, previous) = (c.name_icon, std::mem::replace(&mut c.name, name.clone()));
            let result = controller
                .ble_connection
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|conn| ble::write_channel_label(conn, ch, icon, &name)));
            match result {
                Some(Ok(())) => log!("[APP] Channel {} renamed to \"{}\"", ch + 1, name),
                Some(Err(e)) => {
                    log_error!("[APP] Renaming channel {} failed: {}", ch + 1, e);
                    controller.channels[ch as usize].name = previous;
                }
                None => {
                    log_warn!("[APP] No BLE connection for renaming");
                    controller.channels[ch as usize].name = previous;
                }
            }
        }

        InterfaceMessage::EqLow(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.four_band_eq.low = value;
            c.four_band_eq.low_synced = true;
        }
        InterfaceMessage::EqLowMid(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.four_band_eq.low_mid = value;
            c.four_band_eq.low_mid_synced = true;
        }
        InterfaceMessage::EqHiMid(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.four_band_eq.hi_mid = value;
            c.four_band_eq.hi_mid_synced = true;
        }
        InterfaceMessage::EqHi(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.four_band_eq.hi = value;
            c.four_band_eq.hi_synced = true;
        }

        InterfaceMessage::SendMon1(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.sends.mon1 = value;
            c.sends.mon1_synced = true;
        }
        InterfaceMessage::SendMon2(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.sends.mon2 = value;
            c.sends.mon2_synced = true;
        }
        InterfaceMessage::SendFx1(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.sends.fx1 = value;
            c.sends.fx1_synced = true;
        }
        InterfaceMessage::SendFx2(ch, value) => {
            let c = &mut controller.channels[ch as usize];
            c.sends.fx2 = value;
            c.sends.fx2_synced = true;
        }

        InterfaceMessage::BusLevel(bus_idx, _, value) => {
            let b = &mut controller.buses[bus_idx as usize];
            b.bus_strip.level = value;
            b.bus_strip.level_synced = true;
        }
        InterfaceMessage::BusBalance(bus_idx, _, value) => {
            let b = &mut controller.buses[bus_idx as usize];
            b.bus_strip.balance = value;
            b.bus_strip.balance_synced = true;
        }
        InterfaceMessage::BusLimiter(bus_idx, _, value) => {
            let b = &mut controller.buses[bus_idx as usize];
            b.bus_strip.limiter = value;
            b.bus_strip.limiter_synced = true;
        }
        InterfaceMessage::BusNineBandEq(bus_idx, _, band_index, value) => {
            let eq = &mut controller.buses[bus_idx as usize].nine_band_eq;
            match band_index {
                0 => eq.freq_62_hz = value,
                1 => eq.freq_125_hz = value,
                2 => eq.freq_250_hz = value,
                3 => eq.freq_500_hz = value,
                4 => eq.freq_1_khz = value,
                5 => eq.freq_2_khz = value,
                6 => eq.freq_4_khz = value,
                7 => eq.freq_8_khz = value,
                8 => eq.freq_16_khz = value,
                _ => {}
            }
            if (band_index as usize) < 9 {
                eq.bands_synced[band_index as usize] = true;
            }
        }

        InterfaceMessage::FxPreset(fx_id, value) => {
            let f = &mut controller.fx_slots[fx_id as usize];
            f.preset = value;
            f.preset_synced = true;
        }
        InterfaceMessage::FxParam1(fx_id, value) => {
            let f = &mut controller.fx_slots[fx_id as usize];
            f.param1 = value;
            f.param1_synced = true;
        }
        InterfaceMessage::FxParam2(fx_id, value) => {
            let f = &mut controller.fx_slots[fx_id as usize];
            f.param2 = value;
            f.param2_synced = true;
        }
        InterfaceMessage::FxMute => {
            controller.fx_muted = !controller.fx_muted;
            if let Some(conn) = controller.midi_conn.as_mut() {
                send_cc(conn, 15, 1, if controller.fx_muted { 127 } else { 0 });
            }
        }
        InterfaceMessage::TapTempo => {}

        InterfaceMessage::Tick => {
            controller.tick_counter = controller.tick_counter.wrapping_add(1);

            let pending: Vec<Vec<u8>> = controller
                .sysex_receiver
                .as_ref()
                .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
                .unwrap_or_default();

            for data in pending {
                log!("[SYSEX] Received data ({} bytes)", data.len());

                #[cfg(any(debug_assertions, feature = "dev-tools"))]
                if controller.calibration.is_running() {
                    controller.calibration.on_dump_received(data);
                    continue;
                }

                if let Some(dump) = sysex_parser::validate_sysex_dump(&data) {
                    sysex_parser::apply_dump_to_controller(&dump, controller);
                }
            }

            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            if controller.calibration.is_running() {
                let action = controller.calibration.tick();
                if let Some((midi_ch, cc, value)) = action.send_cc {
                    if let Some(conn) = controller.midi_conn.as_mut() {
                        send_cc(conn, midi_ch, cc, value);
                    }
                }
                if let Some((midi_ch, program)) = action.send_pc {
                    if let Some(conn) = controller.midi_conn.as_mut() {
                        service::midi::send_program_change(conn, midi_ch, program);
                    }
                }
                if action.trigger_dump {
                    match try_ble_dump_trigger(controller) {
                        Some(Ok(_)) => {}
                        Some(Err(e)) => log_error!("[CALIB] Dump trigger failed: {}", e),
                        None => log_warn!("[CALIB] No BLE connection for dump trigger"),
                    }
                }
            }

            if let Some(ref ble_rx) = controller.ble_status_receiver {
                while let Ok(status) = ble_rx.try_recv() {
                    controller.ble_status = status;
                    if status == ble::BleStatus::Connected {
                        // The connect thread has just requested meters.
                        controller.ble_last_meter_request = Some(std::time::Instant::now());
                    }
                    log!("[BLE] Status: {}", status);
                }
            }

            process_ble_packets(controller);
            maintain_live_link(controller);

            if let Some(pending_at) = controller.snapshot_resync_at {
                if pending_at.elapsed().as_millis() >= SNAPSHOT_RESYNC_DELAY_MS as u128 {
                    controller.snapshot_resync_at = None;
                    match request_resync(controller) {
                        Some(Ok(_)) => {
                            controller.last_sync_time = Some(std::time::Instant::now());
                            log!("[APP] Post-snapshot resync triggered");
                        }
                        Some(Err(e)) => log_error!("[APP] Post-snapshot resync failed: {}", e),
                        None => log_warn!("[APP] No BLE connection for post-snapshot resync"),
                    }
                }
            }

            if controller.ble_status == ble::BleStatus::Connected {
                if let Some(interval_secs) = controller.sync_interval.as_secs() {
                    let should_sync = controller
                        .last_sync_time
                        .map(|t| t.elapsed().as_secs() >= interval_secs)
                        .unwrap_or(true);
                    if should_sync {
                        match request_resync(controller) {
                            Some(Ok(_)) => {
                                controller.last_sync_time = Some(std::time::Instant::now());
                                log!("[APP] Auto-sync triggered");
                            }
                            Some(Err(e)) => log_error!("[APP] Auto-sync dump failed: {}", e),
                            None => {}
                        }
                    }
                }
            }
        }

        InterfaceMessage::BleConnect => {
            let now = std::time::Instant::now();
            let is_double = controller
                .ble_last_click
                .map(|prev| now.duration_since(prev).as_millis() < 500)
                .unwrap_or(false);
            if is_double {
                controller.ble_last_click = None;
                start_ble_connection(controller);
            } else {
                controller.ble_last_click = Some(now);
            }
        }

        InterfaceMessage::BleRequestDump => {
            controller.sync_last_click = Some(std::time::Instant::now());
            match request_resync(controller) {
                Some(Ok(_)) => {
                    controller.last_sync_time = Some(std::time::Instant::now());
                    log!("[APP] Dump trigger sent via BLE");
                }
                Some(Err(e)) => log_error!("[APP] Dump trigger failed: {}", e),
                None => log_warn!("[APP] No BLE connection for dump trigger"),
            }
        }

        InterfaceMessage::LoadSnapshot(n) => {
            log!("[APP] Loading snapshot {}", n + 1);
            controller.mark_all_unsynced();
            controller.snapshot_resync_at = Some(std::time::Instant::now());
        }
        InterfaceMessage::ResetMixer => {
            log!("[APP] Resetting mixer to default");
            controller.mark_all_unsynced();
            controller.snapshot_resync_at = Some(std::time::Instant::now());
        }

        InterfaceMessage::ThemeChanged(theme) => {
            controller.theme = theme;
        }
        InterfaceMessage::SyncIntervalChanged(interval) => {
            controller.sync_interval = interval;
            log!("[APP] Sync interval changed to {}", interval);
        }
        InterfaceMessage::OpenManual => {
            open_url("https://github.com/abelroes/flow-8-midi/blob/main/docs/MANUAL.md");
        }
        InterfaceMessage::OpenRepository => {
            open_url("https://github.com/abelroes/flow-8-midi");
        }
        InterfaceMessage::OpenDonation => {
            open_url("https://buymeacoffee.com/abelroes");
        }
        InterfaceMessage::CopyDebugLog => {
            let export = logger::export_log();
            if let Ok(mut child) = std::process::Command::new(clipboard_cmd())
                .stdin(std::process::Stdio::piped())
                .spawn()
            {
                if let Some(ref mut stdin) = child.stdin {
                    use std::io::Write;
                    let _ = stdin.write_all(export.as_bytes());
                }
                let _ = child.wait();
                log!("[APP] Debug log copied to clipboard");
            } else {
                log_warn!("[APP] Could not access clipboard");
            }
        }
        #[cfg(any(debug_assertions, feature = "dev-tools"))]
        InterfaceMessage::CopyHexDump => {
            if let Some(ref dump) = controller.last_sysex_dump {
                let hex = sysex_parser::format_hex_dump(dump);
                if let Ok(mut child) = std::process::Command::new(clipboard_cmd())
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                {
                    if let Some(ref mut stdin) = child.stdin {
                        use std::io::Write;
                        let _ = stdin.write_all(hex.as_bytes());
                    }
                    let _ = child.wait();
                    log!("[APP] Hex dump copied to clipboard ({} bytes)", dump.len());
                }
            } else {
                log_warn!("[APP] No SysEx dump available to copy");
            }
        }
        InterfaceMessage::SaveDebugLog => {
            let export = logger::export_log();
            let filename = format!(
                "flow8-debug-{}.log",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            );
            match std::fs::write(&filename, &export) {
                Ok(_) => log!("[APP] Debug log saved to {}", filename),
                Err(e) => log_error!("[APP] Failed to save debug log: {}", e),
            }
        }
        #[cfg(any(debug_assertions, feature = "dev-tools"))]
        InterfaceMessage::CalibrateStart => {
            if controller.calibration.is_running() {
                log_warn!("[APP] Calibration already in progress");
                return;
            }
            if controller.midi_conn.is_none() {
                log_warn!("[APP] Cannot calibrate: no MIDI connection");
                return;
            }
            let has_ble = controller
                .ble_connection
                .lock()
                .ok()
                .map(|g| g.is_some())
                .unwrap_or(false);
            if !has_ble {
                log_warn!("[APP] Cannot calibrate: no BLE connection (needed to trigger dumps)");
                return;
            }
            log!("[APP] Starting SysEx calibration...");
            controller.calibration.start();
        }
        #[cfg(any(debug_assertions, feature = "dev-tools"))]
        InterfaceMessage::DigestRun => {
            log!("[APP] Running file-based digest...");
            match service::sysex_calibration::run_file_based_digest() {
                Ok(summary) => log!("[APP] Digest complete: {}", summary),
                Err(e) => log_warn!("[APP] Digest failed: {}", e),
            }
        }
    }
}
