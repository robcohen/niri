use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::thread;
use std::time::Duration;

use zbus::zvariant::{OwnedFd, OwnedObjectPath, Value};

const DEST: &str = "org.gnome.Mutter.InputCapture";
const ROOT: &str = "/org/gnome/Mutter/InputCapture";
const IFACE: &str = "org.gnome.Mutter.InputCapture";
const SIFACE: &str = "org.gnome.Mutter.InputCapture.Session";
const RDEST: &str = "org.gnome.Mutter.RemoteDesktop";
const RROOT: &str = "/org/gnome/Mutter/RemoteDesktop";
const RIFACE: &str = "org.gnome.Mutter.RemoteDesktop";
const RSIFACE: &str = "org.gnome.Mutter.RemoteDesktop.Session";

fn main() {
    let conn = zbus::blocking::Connection::session().unwrap();

    // --- InputCapture session lifecycle ---
    let reply = conn
        .call_method(Some(DEST), ROOT, Some(IFACE), "CreateSession", &(3u32,))
        .unwrap();
    let path: OwnedObjectPath = reply.body().deserialize().unwrap();
    let path_s = path.to_string();
    let path = path_s.as_str();
    println!("CreateSession => {path}");

    let reply = conn
        .call_method(Some(DEST), path, Some(SIFACE), "GetZones", &())
        .unwrap();
    let (serial, zones): (u32, Vec<(u32, u32, i32, i32)>) = reply.body().deserialize().unwrap();
    println!("GetZones => serial={serial} zones={zones:?}");
    let (w, h, x, y) = zones[0];

    // ConnectToEIS before barriers/enable, like Deskflow.
    let reply = conn
        .call_method(Some(DEST), path, Some(SIFACE), "ConnectToEIS", &())
        .expect("ConnectToEIS");
    let fd: OwnedFd = reply.body().deserialize().expect("deserialize fd");
    let raw_fd = fd.as_raw_fd();
    let out = File::create("/tmp/eis-client.out").unwrap();
    let err = File::create("/tmp/eis-client.err").unwrap();
    let mut cmd = Command::new("/tmp/eis_client");
    cmd.arg("3").stdout(out).stderr(err);
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(raw_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn eis_client");
    drop(fd);
    thread::sleep(Duration::from_millis(300));

    let (bx, by1, by2) = (x + w as i32, y, y + h as i32 - 1);
    let barrier = (bx, by1, bx, by2);
    let reply = conn
        .call_method(
            Some(DEST),
            path,
            Some(SIFACE),
            "AddBarrier",
            &(serial, barrier),
        )
        .unwrap();
    let id: u32 = reply.body().deserialize().unwrap();
    println!("AddBarrier => id={id} rect=({bx},{by1},{bx},{by2})");

    conn.call_method(Some(DEST), path, Some(SIFACE), "Enable", &())
        .expect("Enable");
    println!("Enable => ok");
    thread::sleep(Duration::from_millis(200));

    // --- RemoteDesktop to inject input into niri ---
    let reply = conn
        .call_method(Some(RDEST), RROOT, Some(RIFACE), "CreateSession", &())
        .expect("RD CreateSession");
    let rd_path: OwnedObjectPath = reply.body().deserialize().unwrap();
    let rd_s = rd_path.to_string();
    let rd = rd_s.as_str();
    println!("RD CreateSession => {rd}");
    conn.call_method(Some(RDEST), rd, Some(RSIFACE), "Start", &())
        .expect("RD Start");
    println!("RD Start => ok");
    thread::sleep(Duration::from_millis(200));

    // Large relative motion should hit the right-edge barrier.
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyPointerMotionRelative",
        &(10000.0f64, 0.0f64),
    )
    .expect("NotifyPointerMotionRelative barrier");
    println!("injected barrier-crossing motion");
    thread::sleep(Duration::from_millis(400));

    // While activated, these must be forwarded to the EIS client.
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyPointerMotionRelative",
        &(5.0f64, -3.0f64),
    )
    .expect("NotifyPointerMotionRelative captured");
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyPointerButton",
        &(272i32, true),
    )
    .expect("NotifyPointerButton down");
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyPointerButton",
        &(272i32, false),
    )
    .expect("NotifyPointerButton up");
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyKeyboardKeycode",
        &(1u32, true),
    )
    .expect("NotifyKeyboardKeycode down");
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyKeyboardKeycode",
        &(1u32, false),
    )
    .expect("NotifyKeyboardKeycode up");
    conn.call_method(
        Some(RDEST),
        rd,
        Some(RSIFACE),
        "NotifyPointerAxisDiscrete",
        &(0u32, 2i32),
    )
    .expect("NotifyPointerAxisDiscrete");
    println!("injected captured motion/button/keycode/scroll");
    thread::sleep(Duration::from_millis(300));

    // Release with cursor_position option.
    let mut opts = HashMap::<String, Value>::new();
    opts.insert(
        "cursor_position".to_owned(),
        Value::new((500.5f64, 400.5f64)),
    );
    conn.call_method(Some(DEST), path, Some(SIFACE), "Release", &opts)
        .expect("Release");
    println!("Release => ok");
    thread::sleep(Duration::from_millis(300));

    // Disable after release should emit Disabled.
    conn.call_method(Some(DEST), path, Some(SIFACE), "Disable", &())
        .expect("Disable");
    println!("Disable => ok");
    thread::sleep(Duration::from_millis(200));

    conn.call_method(Some(DEST), path, Some(SIFACE), "Close", &())
        .expect("Close");
    println!("Close => ok");
    thread::sleep(Duration::from_millis(200));

    let _ = child.kill();
    let _ = child.wait();
    let _ = conn.call_method(Some(RDEST), rd, Some(RSIFACE), "Stop", &());
    println!("DONE");
}
