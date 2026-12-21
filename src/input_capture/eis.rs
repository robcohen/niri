//! EIS transport for InputCapture sessions.

use std::io;
use std::time::Duration;

use calloop::timer::{TimeoutAction, Timer};
use calloop::PostAction;
use reis::calloop::EisRequestSourceEvent;
use reis::ei::handshake::ContextType;
use reis::eis::device::DeviceType;
use reis::request::{Connection, Device, DeviceCapability, EisRequest, Seat};
use smithay::backend::input::{AxisSource, Keycode};
use smithay::backend::libei::EiRegion;

use crate::input_capture::capabilities::{filter_requested_device_capabilities, seat_capabilities};
use crate::input_capture::CaptureState;
use crate::niri::State;
use crate::utils::{ei_regions, get_monotonic_time, InputCaptureSessionId};

pub(super) struct CaptureEis {
    pub(super) connection: Connection,
    pub(super) seat: Seat,
    pub(super) pointer: Option<Device>,
    pub(super) keyboard: Option<Device>,
    /// Whether the last flush stopped on a full socket and still has buffered bytes.
    pub(super) flush_pending: bool,
}

impl CaptureEis {
    pub(super) fn now_us(&self) -> u64 {
        get_monotonic_time().as_micros() as u64
    }

    /// Flushes buffered EIS messages, returning `true` when the socket is
    /// backpressured and a retry was scheduled.
    pub(super) fn flush(&mut self) -> bool {
        loop {
            match self.connection.flush() {
                Ok(()) => {
                    self.flush_pending = false;
                    return false;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if !self.flush_pending {
                        debug!("input capture EIS socket is backpressured; retrying flush");
                    }
                    self.flush_pending = true;
                    return true;
                }
                Err(err) => {
                    warn!("error flushing input capture EIS connection: {err:?}");
                    self.flush_pending = false;
                    return false;
                }
            }
        }
    }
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

impl State {
    fn input_capture_regions(&self) -> Vec<EiRegion> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        ei_regions(&ipc_outputs)
    }

    pub(super) fn ensure_input_capture_eis_devices(
        &mut self,
        id: InputCaptureSessionId,
        want_pointer: bool,
        want_keyboard: bool,
        start_emulating_if_active: bool,
    ) -> Result<(), String> {
        let Some((session_capabilities, keymap_file)) =
            self.niri.input_capture.sessions.get(&id).map(|sess| {
                (
                    sess.capabilities,
                    sess.keymap.as_ref().map(|keymap| keymap.file()),
                )
            })
        else {
            return Ok(());
        };
        let (want_pointer, want_keyboard) =
            filter_requested_device_capabilities(want_pointer, want_keyboard, session_capabilities);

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
            let file = keymap_file.ok_or_else(|| "Backend has no keymap".to_owned())?;
            let device = eis.seat.add_device(
                Some("captured keyboard"),
                DeviceType::Virtual,
                DeviceCapability::Keyboard.into(),
                move |device| {
                    let keyboard = device.interface::<reis::eis::Keyboard>().unwrap();
                    let _ = file.with_fd(true, |fd, len| {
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
        self.flush_input_capture_eis(id);
        Ok(())
    }

    pub(super) fn create_input_capture_eis_source(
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
                    self.clear_input_capture_eis_session(id, true);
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

                let seat =
                    connection.add_seat(Some("default"), seat_capabilities(session_capabilities));
                let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                    return Ok(PostAction::Remove);
                };
                sess.eis = Some(CaptureEis {
                    connection: connection.clone(),
                    seat,
                    pointer: None,
                    keyboard: None,
                    flush_pending: false,
                });
                self.flush_input_capture_eis(id);
            }
            EisRequestSourceEvent::Request(request) => match request {
                EisRequest::Bind(bind) => {
                    let want_pointer = bind.capabilities.contains(DeviceCapability::Pointer)
                        || bind.capabilities.contains(DeviceCapability::Button)
                        || bind.capabilities.contains(DeviceCapability::Scroll);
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
                        let is_active = self
                            .niri
                            .input_capture
                            .sessions
                            .get(&id)
                            .is_some_and(|sess| sess.state == CaptureState::Activated);
                        if is_active {
                            self.input_capture_send_modifiers(id);
                        }
                    }
                    self.flush_input_capture_eis(id);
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
                    self.flush_input_capture_eis(id);
                    let no_devices = self
                        .niri
                        .input_capture
                        .sessions
                        .get(&id)
                        .and_then(|sess| sess.eis.as_ref())
                        .is_some_and(|eis| eis.pointer.is_none() && eis.keyboard.is_none());
                    if no_devices {
                        self.disable_input_capture_session(id, true);
                    }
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

    fn clear_input_capture_eis_session(&mut self, id: InputCaptureSessionId, disable: bool) {
        let flush_token = self
            .niri
            .input_capture
            .sessions
            .get_mut(&id)
            .and_then(|sess| {
                sess.eis_token = None;
                sess.eis = None;
                sess.eis_flush_retry.take()
            });
        if let Some(token) = flush_token {
            self.niri.event_loop.remove(token);
        }
        if disable {
            self.disable_input_capture_session(id, true);
        }
    }

    pub(super) fn flush_input_capture_eis(&mut self, id: InputCaptureSessionId) {
        let pending = match self.niri.input_capture.sessions.get_mut(&id) {
            Some(sess) => sess.eis.as_mut().is_some_and(|eis| eis.flush()),
            None => return,
        };
        self.update_input_capture_eis_flush_timer(id, pending);
    }

    fn update_input_capture_eis_flush_timer(&mut self, id: InputCaptureSessionId, pending: bool) {
        const EIS_FLUSH_RETRY_INTERVAL: Duration = Duration::from_millis(10);
        let has_timer = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .is_some_and(|sess| sess.eis_flush_retry.is_some());
        if pending && !has_timer {
            let token = self.niri.event_loop.insert_source(
                Timer::from_duration(EIS_FLUSH_RETRY_INTERVAL),
                move |_, _, state: &mut State| {
                    let pending = match state.niri.input_capture.sessions.get_mut(&id) {
                        Some(sess) => sess.eis.as_mut().is_some_and(|eis| eis.flush()),
                        None => false,
                    };
                    if pending {
                        TimeoutAction::ToDuration(EIS_FLUSH_RETRY_INTERVAL)
                    } else {
                        if let Some(sess) = state.niri.input_capture.sessions.get_mut(&id) {
                            sess.eis_flush_retry = None;
                        }
                        TimeoutAction::Drop
                    }
                },
            );
            match token {
                Ok(token) => {
                    if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                        sess.eis_flush_retry = Some(token);
                    }
                }
                Err(err) => {
                    warn!("failed to schedule input capture EIS flush retry: {err:?}");
                }
            }
        } else if !pending && has_timer {
            let token = self
                .niri
                .input_capture
                .sessions
                .get_mut(&id)
                .and_then(|sess| sess.eis_flush_retry.take());
            if let Some(token) = token {
                self.niri.event_loop.remove(token);
            }
        }
    }

    fn with_input_capture_eis<F>(&mut self, id: InputCaptureSessionId, f: F)
    where
        F: FnOnce(&mut CaptureEis),
    {
        if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
            if let Some(eis) = sess.eis.as_mut() {
                f(eis);
            }
        }
        self.flush_input_capture_eis(id);
    }

    fn send_input_capture_modifiers(eis: &mut CaptureEis, mods: (u32, u32, u32, u32)) {
        if let Some(device) = &eis.keyboard {
            if let Some(keyboard) = device.interface::<reis::eis::Keyboard>() {
                eis.connection.with_next_serial(|serial| {
                    keyboard.modifiers(serial, mods.0, mods.1, mods.2, mods.3);
                });
            }
        }
    }

    pub(super) fn input_capture_send_modifiers(&mut self, id: InputCaptureSessionId) {
        let Some(mods) = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .and_then(|sess| sess.current_modifiers())
        else {
            return;
        };
        self.with_input_capture_eis(id, |eis| {
            Self::send_input_capture_modifiers(eis, mods);
        });
    }

    pub(super) fn input_capture_send_pointer_motion(
        &mut self,
        id: InputCaptureSessionId,
        dx: f64,
        dy: f64,
    ) {
        self.with_input_capture_eis(id, |eis| {
            if let Some(device) = &eis.pointer {
                if let Some(pointer) = device.interface::<reis::eis::Pointer>() {
                    pointer.motion_relative(dx as f32, dy as f32);
                }
                device.frame(eis.now_us());
            }
        });
    }

    pub(super) fn input_capture_send_button(
        &mut self,
        id: InputCaptureSessionId,
        code: u32,
        pressed: bool,
    ) {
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
        });
    }

    pub(super) fn input_capture_send_key(
        &mut self,
        id: InputCaptureSessionId,
        keycode: Keycode,
        pressed: bool,
        mods: Option<(u32, u32, u32, u32)>,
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
            if let Some(mods) = mods {
                Self::send_input_capture_modifiers(eis, mods);
            }
        });
    }

    pub(super) fn input_capture_send_axis(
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
        });
    }
}
