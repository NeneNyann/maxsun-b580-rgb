use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    net::{Ipv4Addr, UdpSocket},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Command, Stdio},
    ptr::null,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use windows_sys::{
    core::BOOL,
    Win32::{
        Foundation::{GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, WAIT_OBJECT_0},
        System::{
            Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT},
            Threading::{
                CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, CREATE_NO_WINDOW,
                EVENT_MODIFY_STATE,
            },
        },
    },
};

use crate::{
    device::Device,
    protocol::{from_pixels, FRAME_SIZE, LED_COUNT},
};

pub const DEFAULT_PORT: u16 = 4048;
pub const START_USAGE: &str = "ddp [--port <1-65535>] [--background]";
const WORKER_ARG: &str = "--background-worker";
const STOP_EVENT_NAME: &str = r"Global\maxsun-b580-rgb-ddp-stop";
const HEADER_SIZE: usize = 10;
const RGB_SIZE: usize = LED_COUNT * 3;
const VERSION_1_PUSH: u8 = 0x41;
const RGB_SIMPLE: u8 = 0x01;
const RGB_8_BIT: u8 = 0x0B;
const DISPLAY_DESTINATION: u8 = 0x01;

static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Foreground,
    Background,
    Stop,
    Worker,
}

pub fn parse_args(args: &[String]) -> Result<(u16, Mode), String> {
    let mut port = None;
    let mut mode = Mode::Foreground;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--port" if port.is_none() => {
                port = args
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|&n| n != 0);
                if port.is_none() {
                    return Err("--port must be between 1 and 65535".into());
                }
            }
            "--background" if mode == Mode::Foreground => mode = Mode::Background,
            "--stop" if mode == Mode::Foreground => mode = Mode::Stop,
            WORKER_ARG if mode == Mode::Foreground => mode = Mode::Worker,
            _ => return Err(format!("usage: {START_USAGE} or ddp --stop")),
        }
    }
    if mode == Mode::Stop && port.is_some() {
        return Err("usage: ddp --stop".into());
    }
    Ok((port.unwrap_or(DEFAULT_PORT), mode))
}

pub fn start_background(port: u16) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("locate bridge executable: {e}"))?;
    let mut child = Command::new(exe)
        .args(["ddp", WORKER_ARG, "--port", &port.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("start background bridge: {e}"))?;

    let mut message = String::new();
    let output = child.stdout.take().expect("piped child stdout");
    BufReader::new(output)
        .read_line(&mut message)
        .map_err(|e| format!("read bridge startup status: {e}"))?;
    match message.trim_end() {
        "READY" => {
            println!("OpenRGB DDP is running in the background on 127.0.0.1:{port}/UDP.");
            Ok(())
        }
        "" => Err("background bridge exited before reporting readiness".into()),
        error => Err(error.to_owned()),
    }
}

pub fn report_ready(mode: Mode, port: u16) -> Result<(), String> {
    if mode == Mode::Worker {
        let mut output = io::stdout().lock();
        writeln!(output, "READY")
            .and_then(|()| output.flush())
            .map_err(|e| format!("report bridge startup status: {e}"))
    } else {
        println!("Listening for OpenRGB DDP on 127.0.0.1:{port}/UDP. Press Ctrl+C to stop.");
        Ok(())
    }
}

fn stop_event_name() -> Vec<u16> {
    STOP_EVENT_NAME.encode_utf16().chain([0]).collect()
}

pub fn request_stop() -> Result<(), String> {
    let name = stop_event_name();
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Err("no DDP bridge is running".into());
        }
        return Err(format!("open DDP shutdown event: {error}"));
    }
    let event = unsafe { OwnedHandle::from_raw_handle(handle) };
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return Err(format!(
            "request DDP shutdown: {}",
            io::Error::last_os_error()
        ));
    }
    drop(event);
    println!("Requested shutdown of the DDP bridge.");
    Ok(())
}

pub struct Shutdown(OwnedHandle);

impl Shutdown {
    pub fn new() -> Result<Self, String> {
        let name = stop_event_name();
        let handle = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
        let status = unsafe { GetLastError() };
        if handle.is_null() {
            let error = io::Error::from_raw_os_error(status as i32);
            return Err(format!("create DDP shutdown event: {error}"));
        }
        let event = unsafe { OwnedHandle::from_raw_handle(handle) };
        if status == ERROR_ALREADY_EXISTS {
            return Err("a DDP bridge is already running".into());
        }
        Ok(Self(event))
    }

    pub fn requested(&self) -> bool {
        STOP.load(Ordering::Relaxed)
            || unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } == WAIT_OBJECT_0
    }
}

pub fn bind(port: u16) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub fn install_shutdown_handler() -> io::Result<()> {
    if unsafe { SetConsoleCtrlHandler(Some(handle_console_event), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

unsafe extern "system" fn handle_console_event(event: u32) -> BOOL {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        STOP.store(true, Ordering::Relaxed);
        return 1;
    }
    0
}

fn decode_frame(packet: &[u8]) -> Option<[u8; FRAME_SIZE]> {
    if packet.len() != HEADER_SIZE + RGB_SIZE
        || packet[0] != VERSION_1_PUSH
        || !matches!(packet[2], RGB_SIMPLE | RGB_8_BIT)
        || packet[3] != DISPLAY_DESTINATION
        || packet[4..8] != [0; 4]
        || u16::from_be_bytes([packet[8], packet[9]]) as usize != RGB_SIZE
    {
        return None;
    }

    let mut pixels = [(0, 0, 0); LED_COUNT];
    for (pixel, rgb) in pixels.iter_mut().zip(packet[HEADER_SIZE..].chunks_exact(3)) {
        *pixel = (rgb[0], rgb[1], rgb[2]);
    }
    Some(from_pixels(&pixels))
}

pub fn serve(socket: &UdpSocket, device: &Device, shutdown: &Shutdown) -> Result<(), String> {
    let mut packet = [0u8; 65_536];
    let mut last_written = None;

    while !shutdown.requested() {
        let mut latest = None;
        for _ in 0..256 {
            match socket.recv_from(&mut packet) {
                Ok((length, _)) => {
                    if let Some(frame) = decode_frame(&packet[..length]) {
                        latest = Some(frame);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(format!("DDP receive: {error}")),
            }
        }

        if shutdown.requested() {
            break;
        }

        match latest {
            Some(frame) if Some(frame) != last_written => {
                device
                    .write_frame(&frame)
                    .map_err(|e| format!("RGB write: {e}"))?;
                last_written = Some(frame);
            }
            Some(_) => continue,
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
    Ok(())
}
