//! Keymap compilation shared by InputCapture sessions.

use smithay::input::keyboard::{xkb, KeymapFile};

use crate::niri::State;

/// A keymap compiled from the compositor's XKB configuration.
#[derive(Clone)]
pub(super) struct CompiledKeymap {
    keymap: xkb::Keymap,
}

impl CompiledKeymap {
    pub(super) fn from_config(xkb_config: &niri_config::Xkb) -> Option<Self> {
        let config = xkb_config.to_xkb_config();
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            config.rules,
            config.model,
            config.layout,
            config.variant,
            config.options,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        Some(Self { keymap })
    }

    pub(super) fn state(&self) -> xkb::State {
        xkb::State::new(&self.keymap)
    }

    pub(super) fn file(&self) -> KeymapFile {
        KeymapFile::new(&self.keymap)
    }
}

impl State {
    pub(super) fn compile_input_capture_keymap(&self) -> Option<CompiledKeymap> {
        let config = self.niri.config.borrow();
        let keymap = CompiledKeymap::from_config(&config.input.keyboard.xkb);
        if keymap.is_none() {
            warn!("error compiling keymap for input capture");
        }
        keymap
    }
}
