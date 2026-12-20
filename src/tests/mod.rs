use fixture::Fixture;

mod client;
mod fixture;
mod server;
mod test_input_backend;

mod animations;
mod binds;
mod floating;
mod fullscreen;
#[cfg(feature = "xdp-gnome-remote-desktop")]
mod input_capture;
mod layer_shell;
mod pointer_warping;
mod remove_output;
mod transactions;
mod virtual_pointer;
mod window_opening;
