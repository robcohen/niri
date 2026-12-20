//! Capability-mask handling for InputCapture sessions.

use enumflags2::BitFlags;
use reis::request::DeviceCapability;

use crate::dbus::mutter_input_capture::{
    CAPABILITY_KEYBOARD, CAPABILITY_POINTER, SUPPORTED_CAPABILITIES,
};

/// Intersects the requested D-Bus capability mask with what niri implements.
pub(crate) fn requested_session_capabilities(requested: u32) -> u32 {
    requested & SUPPORTED_CAPABILITIES
}

/// Capabilities advertised on the EIS seat for a session.
pub(crate) fn seat_capabilities(session_capabilities: u32) -> BitFlags<DeviceCapability> {
    let mut capabilities = BitFlags::empty();
    if session_capabilities & CAPABILITY_KEYBOARD != 0 {
        capabilities |= DeviceCapability::Keyboard;
    }
    if session_capabilities & CAPABILITY_POINTER != 0 {
        capabilities |=
            DeviceCapability::Pointer | DeviceCapability::Button | DeviceCapability::Scroll;
    }
    capabilities
}

/// Filters the capabilities the EI client asked to bind with the session mask.
pub(crate) fn filter_requested_device_capabilities(
    want_pointer: bool,
    want_keyboard: bool,
    session_capabilities: u32,
) -> (bool, bool) {
    (
        want_pointer && session_capabilities & CAPABILITY_POINTER != 0,
        want_keyboard && session_capabilities & CAPABILITY_KEYBOARD != 0,
    )
}
