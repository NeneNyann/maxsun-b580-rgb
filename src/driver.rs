use std::{
    env, fs, io,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::{
        DiUninstallDriverW, SetupCopyOEMInfW, UpdateDriverForPlugAndPlayDevicesW,
        INSTALLFLAG_FORCE, INSTALLFLAG_NONINTERACTIVE, SPOST_PATH, SP_COPY_NOOVERWRITE,
    },
    Foundation::{
        CloseHandle, GetLastError, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
        HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};

use crate::device::{Device, DEVICE_PATH};

const INF_NAME: &str = "IntelXeGraphicI2cDeviceDriver.inf";
const CAT_NAME: &str = "IntelXeGraphicI2cDeviceDriver.cat";
const SYS_NAME: &str = "IntelXeGraphicI2cDeviceDriver.sys";
const ERROR_NO_SUCH_DEVINST: u32 = 0xE000_020B;
const HW_IDS: &[&str] = &[
    r"{5CDD8C40-2EC8-4363-9629-C43D92197B68}\NF_I2C_Compat",
    r"{5CDD8C40-2EC8-4363-9629-C43D92197B68}\ADR_0X0010",
    r"{5CDD8C40-2EC8-4363-9629-C43D92197B68}\ADR_0X0011",
    r"{5CDD8C40-2EC8-4363-9629-C43D92197B68}\ADR_0X0012",
    r"{5CDD8C40-2EC8-4363-9629-C43D92197B68}\ADR_0X0013",
];

static INF_BYTES: &[u8] = include_bytes!("../driver/IntelXeGraphicI2cDeviceDriver.inf");
static CAT_BYTES: &[u8] = include_bytes!("../driver/IntelXeGraphicI2cDeviceDriver.cat");
static SYS_BYTES: &[u8] = include_bytes!("../driver/IntelXeGraphicI2cDeviceDriver.sys");

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain([0]).collect()
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

struct TempDriver {
    dir: PathBuf,
    inf: PathBuf,
}

impl TempDriver {
    fn create() -> io::Result<Self> {
        let dir = env::temp_dir().join(format!("maxsun-b580-rgb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(INF_NAME), INF_BYTES)?;
        fs::write(dir.join(CAT_NAME), CAT_BYTES)?;
        fs::write(dir.join(SYS_NAME), SYS_BYTES)?;
        Ok(Self {
            inf: dir.join(INF_NAME),
            dir,
        })
    }
}

impl Drop for TempDriver {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct DriverLock(HANDLE);

impl DriverLock {
    fn acquire() -> Result<Self, String> {
        let name = wide(r"Global\maxsun-b580-rgb");
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(format!("create MAXSUN driver mutex: {}", last_error()));
        }

        let error = match unsafe { WaitForSingleObject(handle, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Self(handle)),
            WAIT_TIMEOUT => "another maxsun-b580-rgb command is using the driver".into(),
            _ => format!("lock MAXSUN driver mutex: {}", last_error()),
        };
        unsafe { CloseHandle(handle) };
        Err(error)
    }
}

impl Drop for DriverLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

pub enum DriverCleanup {
    Always,
    NewlyInstalled,
}

pub struct DriverSession {
    published_inf: Option<PathBuf>,
    _lock: DriverLock,
}

impl DriverSession {
    pub fn acquire(cleanup: DriverCleanup) -> Result<(Self, Device), String> {
        let mut session = Self {
            published_inf: None,
            _lock: DriverLock::acquire()?,
        };
        if matches!(cleanup, DriverCleanup::NewlyInstalled) {
            match Device::open() {
                Ok(device) => return Ok((session, device)),
                Err(error)
                    if matches!(
                        error.raw_os_error().map(|code| code as u32),
                        Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
                    ) => {}
                Err(error) => return Err(format!("open {DEVICE_PATH}: {error}")),
            }
        }

        let temp = TempDriver::create().map_err(|e| format!("extract embedded driver: {e}"))?;
        let (published_inf, newly_staged) = stage(&temp.inf)?;
        if newly_staged || matches!(cleanup, DriverCleanup::Always) {
            session.published_inf = Some(published_inf);
        }

        let device = bind(&temp.inf).and_then(|()| {
            wait_for_device_present(Duration::from_secs(8))
                .ok_or_else(|| format!("driver bound, but {DEVICE_PATH} did not appear"))
        });
        match device {
            Ok(device) => Ok((session, device)),
            Err(error) => match session.cleanup() {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(format!("{error}; driver cleanup: {cleanup_error}")),
            },
        }
    }

    pub fn cleanup(&mut self) -> Result<(), String> {
        let Some(inf) = &self.published_inf else {
            return Ok(());
        };

        // Do NOT remove the Intel Xe/Resource Hub child devnode. It is a real
        // PnP child and Windows will simply re-enumerate it. Removing it also
        // creates a race where the next run cannot find a device to bind.
        //
        // DiUninstallDriverW is exactly what we want here: it detaches this
        // package from every device using it, installs another matching driver
        // (or the null driver), and then removes this package from Driver Store.
        uninstall_driver_package(inf)?;

        // The MAXSUN-created user-visible DOS device must disappear once the
        // driver is detached. The underlying Intel child devnode may remain,
        // which is expected and required for the next run to bind immediately.
        if !wait_for_device_absent(Duration::from_secs(8)) {
            return Err(format!(
                "cleanup incomplete: {DEVICE_PATH} is still openable after uninstalling {}",
                inf.display()
            ));
        }

        self.published_inf = None;
        Ok(())
    }
}

impl Drop for DriverSession {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn stage(source_inf: &Path) -> Result<(PathBuf, bool), String> {
    let source = wide(source_inf);
    let mut destination = vec![0u16; 32768];
    let mut required = 0u32;
    let mut component = null_mut();

    let ok = unsafe {
        SetupCopyOEMInfW(
            source.as_ptr(),
            null(),
            SPOST_PATH,
            SP_COPY_NOOVERWRITE,
            destination.as_mut_ptr(),
            destination.len() as u32,
            &mut required,
            &mut component,
        )
    };

    let error = unsafe { GetLastError() };
    if ok == 0 && error != ERROR_FILE_EXISTS {
        return Err(format!(
            "SetupCopyOEMInfW: {}",
            io::Error::from_raw_os_error(error as i32)
        ));
    }

    let len = destination
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(destination.len());
    if len == 0 {
        return Err("SetupCopyOEMInfW did not return the published OEM INF path".into());
    }

    let published_inf = PathBuf::from(String::from_utf16_lossy(&destination[..len]));
    Ok((published_inf, ok != 0))
}

fn bind(source_inf: &Path) -> Result<(), String> {
    let inf = wide(source_inf);
    let mut matches = 0usize;
    let mut reboot = 0;
    let mut last_error_seen = None;

    for hardware_id in HW_IDS {
        let hardware_id = wide(hardware_id);
        let ok = unsafe {
            UpdateDriverForPlugAndPlayDevicesW(
                null_mut(),
                hardware_id.as_ptr(),
                inf.as_ptr(),
                INSTALLFLAG_FORCE | INSTALLFLAG_NONINTERACTIVE,
                &mut reboot,
            )
        };

        if ok != 0 {
            matches += 1;
        } else {
            let code = unsafe { GetLastError() };
            if code != ERROR_NO_SUCH_DEVINST {
                last_error_seen = Some(io::Error::from_raw_os_error(code as i32));
            }
        }
    }

    if matches == 0 {
        return Err(last_error_seen
            .map(|e| format!("driver binding failed: {e}"))
            .unwrap_or_else(|| "no matching Intel Xe I2C child device found".into()));
    }
    if reboot != 0 {
        return Err("Windows requested a reboot while binding the driver".into());
    }
    Ok(())
}

fn uninstall_driver_package(published_inf: &Path) -> Result<(), String> {
    let inf = wide(published_inf);
    let mut reboot = 0;
    let ok = unsafe { DiUninstallDriverW(null_mut(), inf.as_ptr(), 0, &mut reboot) };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        if code != ERROR_FILE_NOT_FOUND {
            return Err(format!(
                "DiUninstallDriverW({}): {}",
                published_inf.display(),
                io::Error::from_raw_os_error(code as i32)
            ));
        }
    }
    if reboot != 0 {
        return Err("Windows requested a reboot to finish removing the driver package".into());
    }
    Ok(())
}

fn wait_for_device_present(timeout: Duration) -> Option<Device> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(device) = Device::open() {
            return Some(device);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_device_absent(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match Device::open() {
            Ok(device) => drop(device),
            Err(_) => return true,
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}
