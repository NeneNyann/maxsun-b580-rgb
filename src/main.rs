#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

#[cfg(not(windows))]
compile_error!("maxsun-b580-rgb only supports Windows x64.");

#[cfg(windows)]
mod ddp;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod driver;
#[cfg(windows)]
mod protocol;

#[cfg(windows)]
mod app {
    use std::{
        env,
        io::{self, Write},
    };

    use crate::{
        ddp::{self, Mode},
        device::Device,
        driver::{DriverCleanup, DriverSession},
        protocol::{gradient, parse_frame, parse_rgb, probe_is_valid, solid, static_rainbow},
    };

    fn usage() {
        eprintln!(
            "MAXSUN Intel Arc B580 iCraft RGB\n\n\
             Usage:\n  \
             maxsun-b580-rgb probe\n  \
             maxsun-b580-rgb set <RRGGBB>\n  \
             maxsun-b580-rgb off\n  \
             maxsun-b580-rgb gradient <RRGGBB> <RRGGBB>\n  \
             maxsun-b580-rgb rainbow-static\n  \
             maxsun-b580-rgb frame <30 x RRGGBB>\n  \
             maxsun-b580-rgb {}\n  \
             maxsun-b580-rgb ddp --stop\n\n\
             The DDP bridge listens on 127.0.0.1 (UDP port {} by default).\n\
             Use ddp --stop or press Ctrl+C in the foreground.",
            ddp::START_USAGE,
            ddp::DEFAULT_PORT
        );
    }

    fn verified_probe(device: &Device) -> Result<[u8; 16], String> {
        let response = device.probe().map_err(|e| format!("probe: {e}"))?;
        if !probe_is_valid(&response) {
            return Err("unexpected MCU signature; write refused".into());
        }
        Ok(response)
    }

    fn write(device: &Device, frame: &[u8]) -> Result<(), String> {
        device
            .write_frame(frame)
            .map_err(|e| format!("RGB write: {e}"))
    }

    fn execute(device: &Device, args: &[String]) -> Result<(), String> {
        let response = verified_probe(device)?;

        match args.get(1).map(String::as_str) {
            Some("probe") => {
                print!("MCU:");
                for byte in response {
                    print!(" {byte:02X}");
                }
                println!("\nMAXSUN B580 RGB MCU detected");
                Ok(())
            }
            Some("set") => {
                if args.len() != 3 {
                    return Err("usage: set <RRGGBB>".into());
                }
                let color = parse_rgb(&args[2])?;
                write(device, &solid(color))?;
                println!("set #{:02X}{:02X}{:02X}", color.0, color.1, color.2);
                Ok(())
            }
            Some("off") => {
                if args.len() != 2 {
                    return Err("usage: off".into());
                }
                write(device, &solid((0, 0, 0)))?;
                println!("off");
                Ok(())
            }
            Some("gradient") => {
                if args.len() != 4 {
                    return Err("usage: gradient <RRGGBB> <RRGGBB>".into());
                }
                let start = parse_rgb(&args[2])?;
                let end = parse_rgb(&args[3])?;
                write(device, &gradient(start, end))?;
                println!("gradient #{} -> #{}", args[2], args[3]);
                Ok(())
            }
            Some("rainbow-static") => {
                if args.len() != 2 {
                    return Err("usage: rainbow-static".into());
                }
                write(device, &static_rainbow())?;
                println!("static rainbow");
                Ok(())
            }
            Some("frame") => {
                if args.len() != 2 + crate::protocol::LED_COUNT {
                    return Err(format!(
                        "usage: frame <{} x RRGGBB>",
                        crate::protocol::LED_COUNT
                    ));
                }
                let frame = parse_frame(&args[2..])?;
                write(device, &frame)?;
                println!("custom 30-LED frame set");
                Ok(())
            }
            _ => {
                usage();
                Err("invalid command".into())
            }
        }
    }

    fn serve_ddp(port: u16, mode: Mode) -> Result<(), String> {
        let shutdown = ddp::Shutdown::new()?;
        let socket =
            ddp::bind(port).map_err(|e| format!("cannot listen on 127.0.0.1:{port}/UDP: {e}"))?;
        if mode == Mode::Foreground {
            ddp::install_shutdown_handler()
                .map_err(|e| format!("cannot register Ctrl+C handler: {e}"))?;
        }
        let (mut driver, device) =
            DriverSession::acquire(DriverCleanup::NewlyInstalled).map_err(|e| {
                format!("driver: {e}. Start the bridge from an Administrator terminal.")
            })?;

        let result = (|| {
            if shutdown.requested() {
                return Err("bridge startup cancelled".into());
            }
            verified_probe(&device)?;
            if shutdown.requested() {
                return Err("bridge startup cancelled".into());
            }
            ddp::report_ready(mode, port)?;
            ddp::serve(&socket, &device, &shutdown)
        })();

        drop(device);
        driver
            .cleanup()
            .map_err(|e| format!("driver cleanup: {e}"))?;
        result
    }

    fn run_ddp(args: &[String]) -> i32 {
        let (port, mode) = match ddp::parse_args(args) {
            Ok(options) => options,
            Err(error) => {
                eprintln!("error: {error}");
                return 2;
            }
        };
        let result = match mode {
            Mode::Background => ddp::start_background(port),
            Mode::Stop => ddp::request_stop(),
            Mode::Foreground | Mode::Worker => serve_ddp(port, mode),
        };

        match result {
            Ok(()) => 0,
            Err(error) => {
                if mode == Mode::Worker {
                    let mut output = io::stdout().lock();
                    let _ = writeln!(output, "{error}").and_then(|()| output.flush());
                } else {
                    eprintln!("DDP: {error}");
                }
                1
            }
        }
    }

    pub fn run() -> i32 {
        let args: Vec<String> = env::args().collect();
        if args.len() < 2 {
            usage();
            return 2;
        }
        if args[1] == "ddp" {
            return run_ddp(&args[2..]);
        }

        let (mut driver, device) = match DriverSession::acquire(DriverCleanup::Always) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("driver: {error}\nRun from an elevated Administrator terminal.");
                return 1;
            }
        };

        let result = execute(&device, &args);

        drop(device);

        let cleanup = driver.cleanup();

        if let Err(error) = cleanup {
            eprintln!("driver cleanup: {error}");
            return 4;
        }

        match result {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    std::process::exit(app::run());
}
