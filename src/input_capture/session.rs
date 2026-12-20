//! InputCapture session lifecycle and compositor input interception.

use std::collections::HashSet;

use smithay::backend::input::{
    Axis, ButtonState, InputEvent, InputTime, KeyState, KeyboardKeyEvent, PointerAxisEvent,
    PointerButtonEvent, PointerMotionEvent,
};
use smithay::input::keyboard::{xkb, Keysym};
use smithay::utils::{Logical, Point};

use crate::dbus::mutter_input_capture::{InputCaptureDBusToCalloop, Session as DbusSession};
use crate::input::dbus_remote_desktop_backend::{
    RdAbsolutePosition, RdEventAdapter, RdInputBackend, RdPointerMotionAbsoluteEvent,
    UnitIntervalPointKind,
};
use crate::input_capture::barriers::{
    barrier_hit, check_barrier, zones_from_ipc_outputs, BarrierSide, PointerBarrier, Zone,
};
use crate::input_capture::capabilities::requested_session_capabilities;
use crate::input_capture::{CaptureState, InputCaptureSession};
use crate::niri::State;
use crate::utils::{InputCaptureSessionId, RemoteDesktopSessionId};

impl State {
    fn input_capture_zones(&self) -> Vec<Zone> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        zones_from_ipc_outputs(&ipc_outputs)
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
                let keymap = self.compile_input_capture_keymap();
                let cancel_state = keymap.as_ref().map(|keymap| keymap.state());
                let sess = InputCaptureSession {
                    state: CaptureState::Init,
                    capabilities: requested_session_capabilities(capabilities),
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
                    keymap,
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

        let cancel_state = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .and_then(|sess| sess.keymap.as_ref().map(|keymap| keymap.state()));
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

    pub(super) fn disable_input_capture_session(&mut self, id: InputCaptureSessionId, emit: bool) {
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
            // Deliberately keep `sess.barriers`: Mutter clears them when disabling, but
            // Deskflow's handleDisabled re-enables the session without re-adding its
            // barriers. They are only cleared by ClearBarriers or session destruction.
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
            }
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
