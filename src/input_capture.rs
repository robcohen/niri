//! `org.gnome.Mutter.InputCapture` state and EIS integration.
//!
//! Mirror of Mutter's `MetaInputCaptureSession`: a session owns a set of
//! pointer barriers placed on the outer edges of the logical-monitor layout.
//! When the pointer hits a barrier while the session is enabled, the session
//! activates: the compositor hides the cursor, starts emulating its pointer and
//! keyboard over the session's EIS connection, and forwards subsequent pointer
//! and keyboard input to the EI client (Deskflow) instead of handling it
//! locally. Releasing the session (with an optional cursor position) stops
//! emulating and returns control to the compositor.

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Instant;

use calloop::{PostAction, RegistrationToken};
use enumflags2::BitFlag;
use reis::calloop::EisRequestSourceEvent;
use reis::ei::handshake::ContextType;
use reis::eis::device::DeviceType;
use reis::request::{Connection, Device, DeviceCapability, EisRequest, Seat};
use smithay::backend::input::{
    Axis, AxisSource, ButtonState, InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode,
    PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::backend::libei::EiRegion;
use smithay::input::keyboard::{xkb, KeymapFile, Keysym};
use smithay::utils::{Logical, Point, Rectangle, Size};
use zbus::object_server::SignalEmitter;

use crate::backend::IpcOutputMap;
use crate::dbus::mutter_input_capture::{
    InputCaptureDBusToCalloop, Session as DbusSession, CAPABILITY_KEYBOARD, CAPABILITY_POINTER,
    SUPPORTED_CAPABILITIES,
};
use crate::input::dbus_remote_desktop_backend::{
    RdAbsolutePosition, RdEventAdapter, RdInputBackend, RdPointerMotionAbsoluteEvent,
    UnitIntervalPointKind,
};
use crate::niri::State;
use crate::utils::{InputCaptureSessionId, RemoteDesktopSessionId};

#[derive(Default)]
pub struct InputCaptureState {
    pub sessions: HashMap<InputCaptureSessionId, InputCaptureSession>,
    pub active_session: Option<InputCaptureSessionId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureState {
    Init,
    Enabled,
    Activated,
    Closed,
}

#[derive(Clone, Copy, Debug)]
enum BarrierSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug)]
struct PointerBarrier {
    id: u32,
    side: BarrierSide,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
}

struct CaptureEis {
    connection: Connection,
    seat: Seat,
    pointer: Option<Device>,
    keyboard: Option<Device>,
    start: Instant,
}

impl CaptureEis {
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn flush(&self) {
        let _ = self.connection.flush();
    }
}

pub struct InputCaptureSession {
    state: CaptureState,
    capabilities: u32,
    signal_ctx: SignalEmitter<'static>,
    zones_serial: u32,
    barriers: Vec<PointerBarrier>,
    activation_id: u32,
    cancel_requested: bool,
    want_eis_pointer: bool,
    want_eis_keyboard: bool,
    pointer_buttons_pressed: HashSet<u32>,
    keys_pressed: HashSet<Keycode>,
    cancel_state: Option<xkb::State>,
    eis: Option<CaptureEis>,
    eis_token: Option<RegistrationToken>,
}

#[derive(Clone, Copy, Debug)]
struct Zone {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn zones_from_ipc_outputs(ipc_outputs: &IpcOutputMap) -> Vec<Zone> {
    let mut zones: Vec<Zone> = ipc_outputs
        .values()
        .filter_map(|output| {
            let logical = output.logical?;
            Some(Zone {
                x: logical.x,
                y: logical.y,
                width: logical.width as i32,
                height: logical.height as i32,
            })
        })
        .collect();
    zones.sort_by_key(|zone| (zone.y, zone.x));
    zones
}

fn ei_regions(ipc_outputs: &IpcOutputMap) -> Vec<EiRegion> {
    let Some(bounding_rect) = crate::utils::global_bounding_rectangle_ipc(ipc_outputs) else {
        return Vec::new();
    };

    ipc_outputs
        .values()
        .filter_map(|output| {
            let logical = output.logical?;
            Some(EiRegion {
                rect: Rectangle::new(
                    Point::from((
                        logical.x - bounding_rect.loc.x,
                        logical.y - bounding_rect.loc.y,
                    )),
                    Size::from((logical.width as i32, logical.height as i32)),
                ),
                scale: logical.scale as f32,
                mapping_id: Some(output.name.clone()),
            })
        })
        .collect()
}

fn advertise_ei_regions(device: &Device, regions: &[EiRegion]) {
    for region in regions {
        if let Some(mapping_id) = &region.mapping_id {
            device.device().region_mapping_id(mapping_id);
        }
        device.device().region(
            region.rect.loc.x.max(0) as u32,
            region.rect.loc.y.max(0) as u32,
            region.rect.size.w.max(0) as u32,
            region.rect.size.h.max(0) as u32,
            region.scale,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineAdjacency {
    None,
    Overlap,
    Contained,
    Partial,
}

fn barrier_adjacency(zone: Zone, x1: i32, y1: i32, x2: i32, y2: i32) -> LineAdjacency {
    let x_min = x1.min(x2);
    let x_max = x1.max(x2);
    let y_min = y1.min(y2);
    let y_max = y1.max(y2);

    if x1 == x2 {
        let x = x1;
        if x < zone.x || x > zone.x + zone.width {
            return LineAdjacency::None;
        }
        if y_max < zone.y || y_min >= zone.y + zone.height {
            return LineAdjacency::None;
        }
        if zone.x + zone.width == x || zone.x == x {
            if y_max > zone.y + zone.height || y_min < zone.y {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else if y1 == y2 {
        let y = y1;
        if y < zone.y || y > zone.y + zone.height {
            return LineAdjacency::None;
        }
        if x_max < zone.x || x_min >= zone.x + zone.width {
            return LineAdjacency::None;
        }
        if zone.y + zone.height == y || zone.y == y {
            if x_max > zone.x + zone.width || x_min < zone.x {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else {
        LineAdjacency::None
    }
}

fn check_barrier(
    zones: &[Zone],
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> Result<BarrierSide, String> {
    if x1 != x2 && y1 != y2 {
        return Err("Barrier coordinates not axis aligned".to_owned());
    }
    if x1 == x2 && y1 == y2 {
        return Err("Barrier cannot be a singularity".to_owned());
    }

    let mut found: Option<(Zone, BarrierSide)> = None;
    for &zone in zones {
        match barrier_adjacency(zone, x1, y1, x2, y2) {
            LineAdjacency::None => {}
            LineAdjacency::Contained => {
                if found.is_some() {
                    return Err("Adjacent to multiple monitor edges".to_owned());
                }
                let side = if x1 == x2 {
                    if x1 == zone.x {
                        BarrierSide::Left
                    } else {
                        BarrierSide::Right
                    }
                } else if y1 == zone.y {
                    BarrierSide::Top
                } else {
                    BarrierSide::Bottom
                };
                found = Some((zone, side));
            }
            LineAdjacency::Overlap => {
                return Err("Line overlaps with monitor region".to_owned());
            }
            LineAdjacency::Partial => {
                return Err("Line partially with monitor region".to_owned());
            }
        }
    }

    found
        .map(|(_, side)| side)
        .ok_or_else(|| "Barrier is not adjacent to any monitor".to_owned())
}

fn barrier_hit(
    barrier: &PointerBarrier,
    old: Point<f64, Logical>,
    new: Point<f64, Logical>,
) -> bool {
    // Niri clamps the pointer to [x, x + width - 1], so a barrier on the
    // right/bottom edge lives one pixel outside the last addressable position.
    let (min_x, max_x) = (barrier.x1.min(barrier.x2), barrier.x1.max(barrier.x2));
    let (min_y, max_y) = (barrier.y1.min(barrier.y2), barrier.y1.max(barrier.y2));

    match barrier.side {
        BarrierSide::Left => {
            old.x >= barrier.x1 as f64
                && new.x < barrier.x1 as f64
                && old.y >= min_y as f64
                && old.y <= max_y as f64
        }
        BarrierSide::Right => {
            let max_inside = barrier.x1 as f64 - 1.0;
            old.x <= max_inside
                && new.x > max_inside
                && old.y >= min_y as f64
                && old.y <= max_y as f64
        }
        BarrierSide::Top => {
            old.y >= barrier.y1 as f64
                && new.y < barrier.y1 as f64
                && old.x >= min_x as f64
                && old.x <= max_x as f64
        }
        BarrierSide::Bottom => {
            let max_inside = barrier.y1 as f64 - 1.0;
            old.y <= max_inside
                && new.y > max_inside
                && old.x >= min_x as f64
                && old.x <= max_x as f64
        }
    }
}

impl State {
    fn input_capture_zones(&self) -> Vec<Zone> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        zones_from_ipc_outputs(&ipc_outputs)
    }

    fn input_capture_regions(&self) -> Vec<EiRegion> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        ei_regions(&ipc_outputs)
    }

    fn compile_input_capture_keymap_from_config(&self) -> Option<xkb::Keymap> {
        let config = self.niri.config.borrow();
        let xkb_config = &config.input.keyboard.xkb;
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            &xkb_config.rules,
            &xkb_config.model,
            &xkb_config.layout,
            &xkb_config.variant,
            xkb_config.options.clone(),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        match keymap {
            Some(keymap) => Some(keymap),
            None => {
                warn!("error compiling keymap for input capture");
                None
            }
        }
    }

    fn compile_input_capture_keymap(&self) -> Option<KeymapFile> {
        let keymap = self.compile_input_capture_keymap_from_config()?;
        Some(KeymapFile::new(&keymap))
    }

    fn compile_input_capture_cancel_state(&self) -> Option<xkb::State> {
        let keymap = self.compile_input_capture_keymap_from_config()?;
        Some(xkb::State::new(&keymap))
    }

    pub fn on_ipc_outputs_changed_input_capture(&mut self) {
        let ids: Vec<InputCaptureSessionId> =
            self.niri.input_capture.sessions.keys().copied().collect();

        for id in ids {
            let signal_ctx = {
                let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                    continue;
                };
                if sess.state == CaptureState::Closed {
                    continue;
                }
                sess.zones_serial = sess.zones_serial.wrapping_add(1);
                sess.signal_ctx.clone()
            };

            self.disable_input_capture_session(id, true);
            self.niri.queue_redraw_all();
            async_io::block_on(async {
                if let Err(err) = DbusSession::zones_changed(&signal_ctx).await {
                    warn!("error emitting input capture ZonesChanged: {err:?}");
                }
            });
        }
    }

    pub fn on_input_capture_msg_from_dbus(&mut self, msg: InputCaptureDBusToCalloop) {
        use InputCaptureDBusToCalloop as M;
        match msg {
            M::CreateSession {
                id,
                capabilities,
                signal_ctx,
                reply,
            } => {
                let cancel_state = self.compile_input_capture_cancel_state();
                let sess = InputCaptureSession {
                    state: CaptureState::Init,
                    capabilities: capabilities & SUPPORTED_CAPABILITIES,
                    signal_ctx,
                    zones_serial: 0,
                    barriers: Vec::new(),
                    activation_id: 0,
                    cancel_requested: false,
                    want_eis_pointer: false,
                    want_eis_keyboard: false,
                    pointer_buttons_pressed: HashSet::new(),
                    keys_pressed: HashSet::new(),
                    cancel_state,
                    eis: None,
                    eis_token: None,
                };
                self.niri.input_capture.sessions.insert(id, sess);
                let _ = reply.send_blocking(Ok(()));
            }
            M::RemoveSession { id } => {
                self.close_input_capture_session(id, false);
            }
            M::GetZones { id, reply } => {
                let zones = self
                    .input_capture_zones()
                    .into_iter()
                    .map(|z| (z.width as u32, z.height as u32, z.x, z.y))
                    .collect();
                let res = match self.niri.input_capture.sessions.get(&id) {
                    Some(sess) => Ok((sess.zones_serial, zones)),
                    None => Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
                };
                let _ = reply.send_blocking(res);
            }
            M::AddBarrier {
                id,
                serial,
                position,
                reply,
            } => {
                let zones = self.input_capture_zones();
                let res = self.add_input_capture_barrier(id, serial, position, &zones);
                let _ = reply.send_blocking(res);
            }
            M::ClearBarriers { id, reply } => {
                let res = match self.niri.input_capture.sessions.get_mut(&id) {
                    Some(sess) => {
                        sess.barriers.clear();
                        Ok(())
                    }
                    None => Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
                };
                let _ = reply.send_blocking(res);
            }
            M::Enable { id, reply } => {
                let res = self.enable_input_capture_session(id);
                let _ = reply.send_blocking(res);
            }
            M::Disable { id, reply } => {
                let res = self.dbus_disable_input_capture_session(id);
                let _ = reply.send_blocking(res);
            }
            M::ConnectToEIS { id, ctx, reply } => {
                let res = self.create_input_capture_eis_source(id, ctx);
                let _ = reply.send_blocking(res);
            }
            M::Release {
                id,
                cursor_position,
                reply,
            } => {
                let res = self.release_input_capture_session(id, cursor_position);
                let _ = reply.send_blocking(res);
            }
            M::Close { id, reply } => {
                self.close_input_capture_session(id, true);
                let _ = reply.send_blocking(Ok(()));
            }
        }
    }

    fn add_input_capture_barrier(
        &mut self,
        id: InputCaptureSessionId,
        serial: u32,
        position: (i32, i32, i32, i32),
        zones: &[Zone],
    ) -> zbus::fdo::Result<u32> {
        let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
            return Err(zbus::fdo::Error::Failed("Unknown session".to_owned()));
        };
        if sess.zones_serial != serial {
            return Err(zbus::fdo::Error::BadAddress("State out of date".to_owned()));
        }
        if sess.state != CaptureState::Init {
            return Err(zbus::fdo::Error::AccessDenied(
                "Session already enabled".to_owned(),
            ));
        }

        let (x1, y1, x2, y2) = position;
        let side = check_barrier(zones, x1, y1, x2, y2).map_err(zbus::fdo::Error::AccessDenied)?;

        let id_value = (1..=u32::MAX)
            .find(|candidate| !sess.barriers.iter().any(|b| b.id == *candidate))
            .unwrap();
        sess.barriers.push(PointerBarrier {
            id: id_value,
            side,
            x1,
            y1,
            x2,
            y2,
        });
        Ok(id_value)
    }

    fn enable_input_capture_session(&mut self, id: InputCaptureSessionId) -> zbus::fdo::Result<()> {
        let (state, barriers, wants_pointer, wants_keyboard) =
            match self.niri.input_capture.sessions.get(&id) {
                Some(sess) => (
                    sess.state,
                    sess.barriers.clone(),
                    sess.want_eis_pointer,
                    sess.want_eis_keyboard,
                ),
                None => {
                    return Err(zbus::fdo::Error::Failed("Unknown session".to_owned()));
                }
            };
        if state != CaptureState::Init {
            return Err(zbus::fdo::Error::Failed("Already enabled".to_owned()));
        }

        if !barriers.is_empty() {
            let zones = self.input_capture_zones();
            for barrier in &barriers {
                if let Err(msg) =
                    check_barrier(&zones, barrier.x1, barrier.y1, barrier.x2, barrier.y2)
                {
                    return Err(zbus::fdo::Error::Failed(format!(
                        "Failed to enable input capture: {msg}"
                    )));
                }
            }
        }

        if wants_pointer || wants_keyboard {
            if let Err(err) =
                self.ensure_input_capture_eis_devices(id, wants_pointer, wants_keyboard, false)
            {
                return Err(zbus::fdo::Error::Failed(format!(
                    "Failed to enable input capture: {err}"
                )));
            }
        }

        let cancel_state = self.compile_input_capture_cancel_state();
        if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
            sess.state = CaptureState::Enabled;
            sess.cancel_requested = false;
            sess.cancel_state = cancel_state;
        }
        Ok(())
    }

    fn dbus_disable_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
    ) -> zbus::fdo::Result<()> {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
        };
        if state != CaptureState::Enabled && state != CaptureState::Activated {
            return Err(zbus::fdo::Error::Failed("Session not enabled".to_owned()));
        }
        self.disable_input_capture_session(id, true);
        Ok(())
    }

    fn disable_input_capture_session(&mut self, id: InputCaptureSessionId, emit: bool) {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return,
        };
        if state == CaptureState::Init || state == CaptureState::Closed {
            return;
        }

        if state == CaptureState::Activated {
            self.deactivate_input_capture_session(id);
        }

        let signal_ctx = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return;
            };
            if let Some(eis) = sess.eis.as_mut() {
                if let Some(device) = eis.pointer.take() {
                    device.remove();
                }
                if let Some(device) = eis.keyboard.take() {
                    device.remove();
                }
                eis.flush();
            }
            sess.pointer_buttons_pressed.clear();
            sess.keys_pressed.clear();
            sess.cancel_requested = false;
            sess.state = CaptureState::Init;
            sess.signal_ctx.clone()
        };
        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
        self.niri.pointer_visibility = crate::niri::PointerVisibility::Visible;
        self.niri.queue_redraw_all();
        if emit {
            async_io::block_on(async {
                if let Err(err) = DbusSession::disabled(&signal_ctx).await {
                    warn!("error emitting input capture Disabled: {err:?}");
                }
            });
        }
    }

    fn deactivate_input_capture_session(&mut self, id: InputCaptureSessionId) {
        let (signal_ctx, activation_id) = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return;
            };
            if sess.state != CaptureState::Activated {
                return;
            };
            sess.state = CaptureState::Enabled;
            if let Some(eis) = sess.eis.as_ref() {
                if let Some(device) = &eis.pointer {
                    device.stop_emulating();
                }
                if let Some(device) = &eis.keyboard {
                    device.stop_emulating();
                }
                eis.flush();
            }
            (sess.signal_ctx.clone(), sess.activation_id)
        };

        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
        self.niri.pointer_visibility = crate::niri::PointerVisibility::Visible;
        self.niri.queue_redraw_all();

        async_io::block_on(async {
            if let Err(err) = DbusSession::deactivated(&signal_ctx, activation_id).await {
                warn!("error emitting input capture Deactivated: {err:?}");
            }
        });
    }

    fn activate_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
        barrier_id: u32,
        pos: (f64, f64),
    ) {
        let (signal_ctx, activation_id) = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return;
            };
            if sess.state != CaptureState::Enabled {
                return;
            }
            sess.state = CaptureState::Activated;
            sess.activation_id = sess.activation_id.wrapping_add(1);
            let activation_id = sess.activation_id;
            sess.cancel_requested = false;

            async_io::block_on(async {
                if let Err(err) =
                    DbusSession::activated(&sess.signal_ctx, barrier_id, activation_id, pos).await
                {
                    warn!("error emitting input capture Activated: {err:?}");
                }
            });

            if let Some(eis) = sess.eis.as_ref() {
                if let Some(device) = &eis.pointer {
                    device.start_emulating(activation_id);
                }
                if let Some(device) = &eis.keyboard {
                    device.start_emulating(activation_id);
                }
                eis.flush();
            }
            (sess.signal_ctx.clone(), activation_id)
        };
        let _ = signal_ctx;
        let _ = activation_id;

        self.niri.input_capture.active_session = Some(id);
        self.niri.pointer_visibility = crate::niri::PointerVisibility::Hidden;
        self.niri.queue_redraw_all();
    }

    fn release_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
        cursor_position: Option<(f64, f64)>,
    ) -> zbus::fdo::Result<()> {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
        };
        if state != CaptureState::Activated {
            return Err(zbus::fdo::Error::AccessDenied(
                "Capture not active".to_owned(),
            ));
        }

        self.deactivate_input_capture_session(id);
        if let Some((x, y)) = cursor_position {
            self.input_capture_warp_pointer(x, y);
        }
        Ok(())
    }

    fn close_input_capture_session(&mut self, id: InputCaptureSessionId, emit_closed: bool) {
        self.disable_input_capture_session(id, false);
        let Some(mut sess) = self.niri.input_capture.sessions.remove(&id) else {
            return;
        };
        if sess.state != CaptureState::Closed {
            sess.state = CaptureState::Closed;
            if let Some(token) = sess.eis_token.take() {
                self.niri.event_loop.remove(token);
            }
            sess.eis = None;
            if emit_closed {
                async_io::block_on(async {
                    if let Err(err) = DbusSession::closed(&sess.signal_ctx).await {
                        warn!("error emitting input capture Closed: {err:?}");
                    }
                });
            }
        }
        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
    }

    fn input_capture_warp_pointer(&mut self, x: f64, y: f64) {
        let Some(bounds) = ({
            let ipc_outputs = self.backend.ipc_outputs();
            let ipc_outputs = ipc_outputs.lock().unwrap();
            crate::utils::global_bounding_rectangle_ipc(&ipc_outputs)
        }) else {
            return;
        };
        let x = x.clamp(bounds.loc.x as f64, (bounds.loc.x + bounds.size.w) as f64);
        let y = y.clamp(bounds.loc.y as f64, (bounds.loc.y + bounds.size.h) as f64);
        let pos = Point::<f64, UnitIntervalPointKind>::new(
            (x - bounds.loc.x as f64) / bounds.size.w as f64,
            (y - bounds.loc.y as f64) / bounds.size.h as f64,
        );
        let session_id = RemoteDesktopSessionId::from(0);
        self.process_input_event::<RdInputBackend>(InputEvent::PointerMotionAbsolute {
            event: RdEventAdapter {
                session_id,
                time: InputTime::now(),
                inner: RdPointerMotionAbsoluteEvent(RdAbsolutePosition { pos }),
            },
        });
    }

    fn ensure_input_capture_eis_devices(
        &mut self,
        id: InputCaptureSessionId,
        want_pointer: bool,
        want_keyboard: bool,
        start_emulating_if_active: bool,
    ) -> Result<(), String> {
        let Some(session_capabilities) = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .map(|sess| sess.capabilities)
        else {
            return Ok(());
        };
        let want_pointer = want_pointer && session_capabilities & CAPABILITY_POINTER != 0;
        let want_keyboard = want_keyboard && session_capabilities & CAPABILITY_KEYBOARD != 0;

        let keymap = if want_keyboard {
            self.compile_input_capture_keymap()
        } else {
            None
        };
        let regions = if want_pointer {
            self.input_capture_regions()
        } else {
            Vec::new()
        };

        let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
            return Ok(());
        };
        sess.want_eis_pointer = want_pointer;
        sess.want_eis_keyboard = want_keyboard;
        let Some(eis) = sess.eis.as_mut() else {
            return Ok(());
        };

        if want_pointer && eis.pointer.is_none() {
            let regions = regions.clone();
            let device = eis.seat.add_device(
                Some("captured relative pointer"),
                DeviceType::Virtual,
                DeviceCapability::Pointer | DeviceCapability::Button | DeviceCapability::Scroll,
                move |device| advertise_ei_regions(device, &regions),
            );
            device.resumed();
            eis.pointer = Some(device);
        } else if !want_pointer {
            if let Some(device) = eis.pointer.take() {
                device.remove();
            }
            sess.pointer_buttons_pressed.clear();
        }

        if want_keyboard && eis.keyboard.is_none() {
            let keymap = keymap.ok_or_else(|| "Backend has no keymap".to_owned())?;
            let device = eis.seat.add_device(
                Some("captured keyboard"),
                DeviceType::Virtual,
                DeviceCapability::Keyboard.into(),
                move |device| {
                    let keyboard = device.interface::<reis::eis::Keyboard>().unwrap();
                    let _ = keymap.with_fd(true, |fd, len| {
                        keyboard.keymap(reis::eis::keyboard::KeymapType::Xkb, len as u32, fd);
                    });
                },
            );
            device.resumed();
            eis.keyboard = Some(device);
        } else if !want_keyboard {
            if let Some(device) = eis.keyboard.take() {
                device.remove();
            }
            sess.keys_pressed.clear();
        }

        if start_emulating_if_active && sess.state == CaptureState::Activated {
            let activation_id = sess.activation_id;
            if let Some(device) = &eis.pointer {
                device.start_emulating(activation_id);
            }
            if let Some(device) = &eis.keyboard {
                device.start_emulating(activation_id);
            }
        }
        eis.flush();
        Ok(())
    }

    fn create_input_capture_eis_source(
        &mut self,
        id: InputCaptureSessionId,
        ctx: reis::eis::Context,
    ) -> zbus::fdo::Result<()> {
        match self.niri.input_capture.sessions.get(&id) {
            Some(sess) if sess.eis.is_some() || sess.eis_token.is_some() => {
                return Err(zbus::fdo::Error::Failed(
                    "Unable to ConnectToEIS: Already gave EIS socket".to_owned(),
                ));
            }
            Some(_) => {}
            None => {
                return Err(zbus::fdo::Error::Failed("Unknown session".to_owned()));
            }
        }
        let source = reis::calloop::EisRequestSource::new(ctx, 1);
        let token = self
            .niri
            .event_loop
            .insert_source(source, move |event, connection, state: &mut State| {
                state.on_input_capture_eis_event(id, event, connection)
            })
            .map_err(|err| {
                zbus::fdo::Error::Failed(format!("Failed to add EIS source: {err:?}"))
            })?;
        if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
            sess.eis_token = Some(token);
        }
        Ok(())
    }

    fn on_input_capture_eis_event(
        &mut self,
        id: InputCaptureSessionId,
        event: Result<EisRequestSourceEvent, reis::Error>,
        connection: &mut Connection,
    ) -> io::Result<PostAction> {
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                warn!("error in input capture EIS connection: {err:?}");
                self.clear_input_capture_eis_session(id, true);
                return Ok(PostAction::Remove);
            }
        };

        match event {
            EisRequestSourceEvent::Connected => {
                if connection.context_type() != ContextType::Receiver {
                    warn!("unexpected sender libei client connected to input capture session");
                    connection.disconnected(
                        reis::eis::connection::DisconnectReason::Mode,
                        Some("Input capture requires a receiver client"),
                    );
                    let _ = connection.flush();
                    self.clear_input_capture_eis_session(id, false);
                    return Ok(PostAction::Remove);
                }

                let Some(session_capabilities) = self
                    .niri
                    .input_capture
                    .sessions
                    .get(&id)
                    .map(|sess| sess.capabilities)
                else {
                    return Ok(PostAction::Remove);
                };

                let mut seat_capabilities = DeviceCapability::empty();
                if session_capabilities & CAPABILITY_KEYBOARD != 0 {
                    seat_capabilities |= DeviceCapability::Keyboard;
                }
                if session_capabilities & CAPABILITY_POINTER != 0 {
                    seat_capabilities |= DeviceCapability::Pointer
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll;
                }

                let seat = connection.add_seat(Some("default"), seat_capabilities);
                let _ = connection.flush();
                let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                    return Ok(PostAction::Remove);
                };
                sess.eis = Some(CaptureEis {
                    connection: connection.clone(),
                    seat,
                    pointer: None,
                    keyboard: None,
                    start: Instant::now(),
                });
            }
            EisRequestSourceEvent::Request(request) => match request {
                EisRequest::Bind(bind) => {
                    let want_pointer = bind.capabilities.contains(DeviceCapability::Pointer)
                        && bind.capabilities.contains(DeviceCapability::Button)
                        && bind.capabilities.contains(DeviceCapability::Scroll);
                    let want_keyboard = bind.capabilities.contains(DeviceCapability::Keyboard);

                    if !want_pointer && !want_keyboard {
                        self.disable_input_capture_session(id, true);
                    } else {
                        let _ = self.ensure_input_capture_eis_devices(
                            id,
                            want_pointer,
                            want_keyboard,
                            true,
                        );
                    }
                    if let Some(sess) = self.niri.input_capture.sessions.get(&id) {
                        if let Some(eis) = &sess.eis {
                            eis.flush();
                        }
                    }
                }
                EisRequest::DeviceClosed(closed) => {
                    let device = closed.device;
                    let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                        return Ok(PostAction::Remove);
                    };
                    let Some(eis) = sess.eis.as_mut() else {
                        return Ok(PostAction::Continue);
                    };
                    if eis.pointer.as_ref() == Some(&device) {
                        eis.pointer = None;
                        sess.pointer_buttons_pressed.clear();
                    } else if eis.keyboard.as_ref() == Some(&device) {
                        eis.keyboard = None;
                        sess.keys_pressed.clear();
                    }
                    device.remove();
                    eis.flush();
                }
                EisRequest::Disconnect => {
                    self.clear_input_capture_eis_session(id, true);
                    return Ok(PostAction::Remove);
                }
                _ => {}
            },
        }
        Ok(PostAction::Continue)
    }

    /// Returns true if the event was consumed by an active input capture session.
    pub fn try_process_input_capture_event<I: smithay::backend::input::InputBackend>(
        &mut self,
        event: &InputEvent<I>,
    ) -> bool {
        let Some(id) = self.niri.input_capture.active_session else {
            return false;
        };

        match event {
            InputEvent::PointerMotion { event } => {
                let dx = event.delta_x();
                let dy = event.delta_y();
                self.input_capture_send_pointer_motion(id, dx, dy);
                true
            }
            InputEvent::PointerMotionAbsolute { .. } => {
                // Input capture only advertises a relative pointer; ignore
                // absolute motion while captured.
                true
            }
            InputEvent::PointerButton { event } => {
                let code = event.button_code();
                let pressed = event.state() == ButtonState::Pressed;
                if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                    if pressed {
                        sess.pointer_buttons_pressed.insert(code);
                    } else {
                        sess.pointer_buttons_pressed.remove(&code);
                    }
                }
                self.input_capture_send_button(id, code, pressed);
                self.maybe_disable_cancelled_input_capture(id);
                true
            }
            InputEvent::PointerAxis { event } => {
                let source = event.source();
                let dx = event.amount(Axis::Horizontal).unwrap_or(0.0);
                let dy = event.amount(Axis::Vertical).unwrap_or(0.0);
                let dx_v120 = event.amount_v120(Axis::Horizontal).unwrap_or(0.0);
                let dy_v120 = event.amount_v120(Axis::Vertical).unwrap_or(0.0);
                self.input_capture_send_axis(id, source, dx, dy, dx_v120, dy_v120);
                true
            }
            InputEvent::Keyboard { event } => {
                let keycode = event.key_code();
                let pressed = event.state() == KeyState::Pressed;

                let mut cancel_combo = false;
                if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                    if let Some(state) = sess.cancel_state.as_mut() {
                        let direction = if pressed {
                            xkb::KeyDirection::Down
                        } else {
                            xkb::KeyDirection::Up
                        };
                        state.update_key(keycode, direction);
                        if pressed
                            && state.key_get_one_sym(keycode) == Keysym::Escape
                            && state
                                .mod_name_is_active(&xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE)
                            && state
                                .mod_name_is_active(&xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE)
                        {
                            cancel_combo = true;
                        }
                    }

                    if pressed {
                        sess.keys_pressed.insert(keycode);
                    } else {
                        sess.keys_pressed.remove(&keycode);
                    }
                    if cancel_combo {
                        sess.cancel_requested = true;
                    }
                }
                self.input_capture_send_key(id, keycode, pressed);
                self.maybe_disable_cancelled_input_capture(id);
                true
            }
            _ => false,
        }
    }

    fn maybe_disable_cancelled_input_capture(&mut self, id: InputCaptureSessionId) {
        let should_disable = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .map(|sess| {
                sess.cancel_requested
                    && sess.keys_pressed.is_empty()
                    && sess.pointer_buttons_pressed.is_empty()
            })
            .unwrap_or(false);
        if should_disable {
            self.disable_input_capture_session(id, true);
        }
    }

    fn clear_input_capture_eis_session(&mut self, id: InputCaptureSessionId, disable: bool) {
        if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
            sess.eis_token = None;
            sess.eis = None;
        }
        if disable {
            self.disable_input_capture_session(id, true);
        }
    }

    fn with_input_capture_eis<F>(&mut self, id: InputCaptureSessionId, f: F)
    where
        F: FnOnce(&CaptureEis),
    {
        if let Some(sess) = self.niri.input_capture.sessions.get(&id) {
            if let Some(eis) = sess.eis.as_ref() {
                f(eis);
            }
        }
    }

    fn input_capture_send_pointer_motion(&mut self, id: InputCaptureSessionId, dx: f64, dy: f64) {
        self.with_input_capture_eis(id, |eis| {
            if let Some(device) = &eis.pointer {
                if let Some(pointer) = device.interface::<reis::eis::Pointer>() {
                    pointer.motion_relative(dx as f32, dy as f32);
                }
                device.frame(eis.now_us());
            }
            eis.flush();
        });
    }

    fn input_capture_send_button(&mut self, id: InputCaptureSessionId, code: u32, pressed: bool) {
        self.with_input_capture_eis(id, |eis| {
            if let Some(device) = &eis.pointer {
                if let Some(button) = device.interface::<reis::eis::Button>() {
                    button.button(
                        code,
                        if pressed {
                            reis::eis::button::ButtonState::Press
                        } else {
                            reis::eis::button::ButtonState::Released
                        },
                    );
                }
                device.frame(eis.now_us());
            }
            eis.flush();
        });
    }

    fn input_capture_send_key(
        &mut self,
        id: InputCaptureSessionId,
        keycode: Keycode,
        pressed: bool,
    ) {
        self.with_input_capture_eis(id, |eis| {
            if let Some(device) = &eis.keyboard {
                if let Some(keyboard) = device.interface::<reis::eis::Keyboard>() {
                    keyboard.key(
                        keycode.raw().saturating_sub(8),
                        if pressed {
                            reis::eis::keyboard::KeyState::Press
                        } else {
                            reis::eis::keyboard::KeyState::Released
                        },
                    );
                }
                device.frame(eis.now_us());
            }
            eis.flush();
        });
    }

    fn input_capture_send_axis(
        &mut self,
        id: InputCaptureSessionId,
        source: AxisSource,
        dx: f64,
        dy: f64,
        dx_v120: f64,
        dy_v120: f64,
    ) {
        let discrete_x = dx_v120.round() as i32;
        let discrete_y = dy_v120.round() as i32;
        self.with_input_capture_eis(id, |eis| {
            if let Some(device) = &eis.pointer {
                if let Some(scroll) = device.interface::<reis::eis::Scroll>() {
                    if source == AxisSource::Wheel && (discrete_x != 0 || discrete_y != 0) {
                        scroll.scroll_discrete(discrete_x, discrete_y);
                    } else if dx != 0.0 || dy != 0.0 {
                        scroll.scroll(dx as f32 * 10.0, dy as f32 * 10.0);
                    }
                }
                device.frame(eis.now_us());
            }
            eis.flush();
        });
    }

    pub fn try_input_capture_barrier_hit(
        &mut self,
        old: Point<f64, Logical>,
        new: Point<f64, Logical>,
    ) -> bool {
        let hit = {
            let sessions = &self.niri.input_capture.sessions;
            sessions.iter().find_map(|(id, sess)| {
                if sess.state != CaptureState::Enabled {
                    return None;
                }
                sess.barriers
                    .iter()
                    .find(|barrier| barrier_hit(barrier, old, new))
                    .map(|barrier| (*id, *barrier))
            })
        };

        let Some((id, barrier)) = hit else {
            return false;
        };

        let mut pos = (old.x, old.y);
        match barrier.side {
            BarrierSide::Left | BarrierSide::Right => pos.0 = barrier.x1 as f64,
            BarrierSide::Top | BarrierSide::Bottom => pos.1 = barrier.y1 as f64,
        }
        self.activate_input_capture_session(id, barrier.id, pos);
        true
    }
}
