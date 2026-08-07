use std::{
    fs, io,
    os::{
        fd::{FromRawFd, IntoRawFd, OwnedFd},
        unix::fs::PermissionsExt,
    },
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{AnyThread, rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{
    NSArray, NSDate, NSDefaultRunLoopMode, NSError, NSFileHandle, NSMutableDictionary, NSRunLoop,
    NSString, NSUInteger, NSURL,
};
use objc2_virtualization::*;

use crate::{
    guest_contract::{CONTROL_SHARE_TAG, STATUS_SHARE_TAG, USER_SHARE_TAG},
    launch_plan::{ResolvedLaunchPlan, SharePlan, validate_resources},
    networking::{PreparedNetworkBackend, USERNET_MAC_ADDRESS},
};

const BYTES_PER_MB: u64 = 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

pub struct ProjectVm {
    vm: Retained<VZVirtualMachine>,
    _network: PreparedNetworkBackend,
}
pub struct MaintenanceVm {
    vm: Retained<VZVirtualMachine>,
}

pub struct VsockConnection {
    descriptor: OwnedFd,
    lifetime: VsockConnectionLifetime,
}

pub struct VsockConnectionLifetime {
    _connection: Retained<VZVirtioSocketConnection>,
}

impl VsockConnection {
    pub fn into_parts(self) -> (OwnedFd, VsockConnectionLifetime) {
        (self.descriptor, self.lifetime)
    }
}

impl ProjectVm {
    pub fn create(
        plan: &ResolvedLaunchPlan,
        control: &Path,
        status: &Path,
        efi_variables: &Path,
        mut network: PreparedNetworkBackend,
    ) -> io::Result<Self> {
        let config =
            create_project_configuration(plan, control, status, efi_variables, &mut network)?;
        let queue = DispatchQueue::main();
        let vm = unsafe {
            VZVirtualMachine::initWithConfiguration_queue(VZVirtualMachine::alloc(), &config, queue)
        };
        Ok(Self {
            vm,
            _network: network,
        })
    }

    pub fn start(&self) -> io::Result<()> {
        start_vm(&self.vm, START_TIMEOUT)
    }

    /// Connect on the VM queue, duplicate the framework-owned descriptor, and
    /// retain its connection object until the associated proxy has completed.
    pub fn connect_vsock(&self, port: u32, timeout: Duration) -> io::Result<VsockConnection> {
        let devices = unsafe { self.vm.socketDevices() };
        if devices.count() != 1 {
            return Err(invalid("Project VM must expose exactly one socket device"));
        }
        let base = devices.objectAtIndex(0);
        let socket = base
            .downcast::<VZVirtioSocketDevice>()
            .map_err(|_| invalid("configured socket device is not virtio"))?;
        let (sender, receiver) = mpsc::channel();
        let completion = RcBlock::new(
            move |connection: *mut VZVirtioSocketConnection, error: *mut NSError| {
                if !error.is_null() {
                    let message = unsafe { format!("{:?}", (&*error).localizedDescription()) };
                    let _ = sender.send(Err(io::Error::other(message)));
                    return;
                }
                if connection.is_null() {
                    let _ = sender.send(Err(invalid("vsock completion returned no connection")));
                    return;
                }
                let retained = unsafe { Retained::retain(connection) }
                    .expect("the connection pointer was checked as non-null");
                let descriptor = unsafe { libc::dup(retained.fileDescriptor()) };
                if descriptor < 0 {
                    let _ = sender.send(Err(io::Error::last_os_error()));
                } else {
                    let _ = sender.send(Ok(VsockConnection {
                        descriptor: unsafe { OwnedFd::from_raw_fd(descriptor) },
                        lifetime: VsockConnectionLifetime {
                            _connection: retained,
                        },
                    }));
                }
            },
        );
        unsafe {
            socket.connectToPort_completionHandler(port, &completion);
        }
        wait_channel(receiver, timeout)
    }

    pub fn state(&self) -> VZVirtualMachineState {
        unsafe { self.vm.state() }
    }
    pub fn has_stopped_or_failed(&self) -> bool {
        matches!(
            self.state(),
            VZVirtualMachineState::Stopped | VZVirtualMachineState::Error
        )
    }
    pub fn wait_for_stop(&self, timeout: Duration) -> io::Result<()> {
        wait_stopped(&self.vm, timeout)
    }
    pub fn stop(&self) -> io::Result<()> {
        stop_vm(&self.vm, STOP_TIMEOUT)
    }
}

impl MaintenanceVm {
    pub fn create(
        kernel: &Path,
        initramfs: &Path,
        disk: &Path,
        control: &Path,
        status: &Path,
        cpu_count: usize,
        ram_mb: u64,
    ) -> io::Result<Self> {
        let config = create_maintenance_configuration(
            kernel, initramfs, disk, control, status, cpu_count, ram_mb,
        )?;
        let vm = unsafe {
            VZVirtualMachine::initWithConfiguration_queue(
                VZVirtualMachine::alloc(),
                &config,
                DispatchQueue::main(),
            )
        };
        Ok(Self { vm })
    }
    pub fn start(&self) -> io::Result<()> {
        start_vm(&self.vm, START_TIMEOUT)
    }
    pub fn wait_for_stop(&self, timeout: Duration) -> io::Result<()> {
        wait_stopped(&self.vm, timeout)
    }
    pub fn stop(&self) -> io::Result<()> {
        stop_vm(&self.vm, STOP_TIMEOUT)
    }
    pub fn has_stopped_or_failed(&self) -> bool {
        matches!(
            unsafe { self.vm.state() },
            VZVirtualMachineState::Stopped | VZVirtualMachineState::Error
        )
    }
}

fn create_project_configuration(
    plan: &ResolvedLaunchPlan,
    control: &Path,
    status: &Path,
    efi_path: &Path,
    network: &mut PreparedNetworkBackend,
) -> io::Result<Retained<VZVirtualMachineConfiguration>> {
    unsafe {
        let config = base_configuration(plan.cpu_count, plan.ram_mb)?;
        let boot_loader = VZEFIBootLoader::init(VZEFIBootLoader::alloc());
        if let Some(parent) = efi_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Ok(metadata) = fs::symlink_metadata(efi_path)
            && !metadata.file_type().is_file()
        {
            return Err(invalid("EFI variable store is not a regular file"));
        }
        let efi_url = nsurl(efi_path)?;
        let store = if efi_path.exists() {
            VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &efi_url)
        } else {
            VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
                VZEFIVariableStore::alloc(),
                &efi_url,
                VZEFIVariableStoreInitializationOptions::AllowOverwrite,
            )
            .map_err(vz_error)?
        };
        fs::set_permissions(efi_path, fs::Permissions::from_mode(0o600))?;
        boot_loader.setVariableStore(Some(&store));
        config.setBootLoader(Some(&boot_loader));
        set_disk(&config, &plan.disk)?;
        set_network(&config, network)?;
        let shares = project_share_devices(&plan.shares, control, status)?;
        config.setDirectorySharingDevices(&shares);
        let socket = VZVirtioSocketDeviceConfiguration::new();
        config.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            socket,
        )]));
        // Serial ports are intentionally left at their empty default.
        config.validateWithError().map_err(vz_error)?;
        Ok(config)
    }
}

fn create_maintenance_configuration(
    kernel: &Path,
    initramfs: &Path,
    disk: &Path,
    control: &Path,
    status: &Path,
    cpu_count: usize,
    ram_mb: u64,
) -> io::Result<Retained<VZVirtualMachineConfiguration>> {
    unsafe {
        let config = base_configuration(cpu_count, ram_mb)?;
        let loader =
            VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &*nsurl(kernel)?);
        loader.setInitialRamdiskURL(Some(&*nsurl(initramfs)?));
        loader.setCommandLine(&NSString::from_str("console=null panic=-1 init=/init"));
        config.setBootLoader(Some(&loader));
        set_disk(&config, disk)?;
        let shares = NSArray::from_retained_slice(&[
            Retained::into_super(single_share(CONTROL_SHARE_TAG, control, true)?),
            Retained::into_super(single_share(STATUS_SHARE_TAG, status, false)?),
        ]);
        config.setDirectorySharingDevices(&shares);
        // Maintenance has no network, vsock, or serial device.
        config.validateWithError().map_err(vz_error)?;
        Ok(config)
    }
}

unsafe fn base_configuration(
    cpu_count: usize,
    ram_mb: u64,
) -> io::Result<Retained<VZVirtualMachineConfiguration>> {
    validate_resources(cpu_count, ram_mb)?;
    let memory_size = ram_mb
        .checked_mul(BYTES_PER_MB)
        .ok_or_else(|| invalid("RAM byte size overflows"))?;
    let cpu_count = NSUInteger::try_from(cpu_count)
        .map_err(|_| invalid("CPU count does not fit the virtualization framework"))?;
    let config = unsafe { VZVirtualMachineConfiguration::new() };
    let platform =
        unsafe { VZGenericPlatformConfiguration::init(VZGenericPlatformConfiguration::alloc()) };
    unsafe {
        config.setPlatform(&platform);
        config.setCPUCount(cpu_count);
        config.setMemorySize(memory_size);
    }
    Ok(config)
}

unsafe fn set_disk(config: &VZVirtualMachineConfiguration, disk: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(disk)?;
    if !metadata.file_type().is_file() {
        return Err(invalid("VM disk is not a regular file"));
    }
    let attachment = unsafe {
        VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(VZDiskImageStorageDeviceAttachment::alloc(), &*nsurl(disk)?, false, VZDiskImageCachingMode::Cached, VZDiskImageSynchronizationMode::Full).map_err(vz_error)?
    };
    let device = unsafe {
        VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &attachment,
        )
    };
    unsafe {
        config.setStorageDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            device,
        )]));
    }
    Ok(())
}

unsafe fn set_network(
    config: &VZVirtualMachineConfiguration,
    backend: &mut PreparedNetworkBackend,
) -> io::Result<()> {
    let device = unsafe { VZVirtioNetworkDeviceConfiguration::new() };
    match backend {
        PreparedNetworkBackend::VzNat => unsafe {
            device.setAttachment(Some(&VZNATNetworkDeviceAttachment::new()));
        },
        PreparedNetworkBackend::Usernet { vm_socket_fd, .. } => {
            let address = unsafe {
                VZMACAddress::initWithString(
                    VZMACAddress::alloc(),
                    &NSString::from_str(USERNET_MAC_ADDRESS),
                )
            }
            .ok_or_else(|| invalid("invalid usernet MAC"))?;
            unsafe {
                device.setMACAddress(&address);
            }
            let fd = vm_socket_fd
                .take()
                .ok_or_else(|| invalid("usernet descriptor already consumed"))?;
            let handle = NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                NSFileHandle::alloc(),
                fd.into_raw_fd(),
                true,
            );
            let attachment = unsafe {
                VZFileHandleNetworkDeviceAttachment::initWithFileHandle(
                    VZFileHandleNetworkDeviceAttachment::alloc(),
                    &handle,
                )
            };
            unsafe {
                device.setAttachment(Some(&attachment));
            }
        }
    }
    unsafe {
        config.setNetworkDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            device,
        )]));
    }
    Ok(())
}

unsafe fn project_share_devices(
    shares: &[SharePlan],
    control: &Path,
    status: &Path,
) -> io::Result<Retained<NSArray<VZDirectorySharingDeviceConfiguration>>> {
    let directories: Retained<NSMutableDictionary<NSString, VZSharedDirectory>> =
        NSMutableDictionary::new();
    for share in shares {
        if !share.host.is_dir() {
            return Err(invalid("shared host path is not a directory"));
        }
        let directory = unsafe {
            VZSharedDirectory::initWithURL_readOnly(
                VZSharedDirectory::alloc(),
                &*nsurl(&share.host)?,
                share.read_only,
            )
        };
        let key = NSString::from_str(&crate::guest_contract::share_tag(&share.host));
        unsafe {
            directories.setObject_forKey(&directory, ProtocolObject::from_ref(&*key));
        }
    }
    let multiple = unsafe {
        VZMultipleDirectoryShare::initWithDirectories(
            VZMultipleDirectoryShare::alloc(),
            &directories,
        )
    };
    let user = unsafe {
        VZVirtioFileSystemDeviceConfiguration::initWithTag(
            VZVirtioFileSystemDeviceConfiguration::alloc(),
            &NSString::from_str(USER_SHARE_TAG),
        )
    };
    unsafe {
        user.setShare(Some(&multiple));
    }
    Ok(NSArray::from_retained_slice(&[
        Retained::into_super(user),
        Retained::into_super(unsafe { single_share(CONTROL_SHARE_TAG, control, true)? }),
        Retained::into_super(unsafe { single_share(STATUS_SHARE_TAG, status, false)? }),
    ]))
}

unsafe fn single_share(
    tag: &str,
    path: &Path,
    read_only: bool,
) -> io::Result<Retained<VZVirtioFileSystemDeviceConfiguration>> {
    unsafe {
        VZVirtioFileSystemDeviceConfiguration::validateTag_error(&NSString::from_str(tag))
            .map_err(vz_error)?;
    }
    let directory = unsafe {
        VZSharedDirectory::initWithURL_readOnly(
            VZSharedDirectory::alloc(),
            &*nsurl(path)?,
            read_only,
        )
    };
    let share = unsafe {
        VZSingleDirectoryShare::initWithDirectory(VZSingleDirectoryShare::alloc(), &directory)
    };
    let device = unsafe {
        VZVirtioFileSystemDeviceConfiguration::initWithTag(
            VZVirtioFileSystemDeviceConfiguration::alloc(),
            &NSString::from_str(tag),
        )
    };
    unsafe {
        device.setShare(Some(&share));
    }
    Ok(device)
}

fn start_vm(vm: &VZVirtualMachine, timeout: Duration) -> io::Result<()> {
    let (sender, receiver) = mpsc::channel();
    let completion = RcBlock::new(move |error: *mut NSError| {
        let _ = sender.send(if error.is_null() {
            Ok(())
        } else {
            Err(io::Error::other(unsafe {
                format!("{:?}", (&*error).localizedDescription())
            }))
        });
    });
    unsafe {
        vm.startWithCompletionHandler(&completion);
    }
    wait_channel(receiver, timeout)
}

fn stop_vm(vm: &VZVirtualMachine, graceful_timeout: Duration) -> io::Result<()> {
    let graceful_error = unsafe {
        if vm.canRequestStop() {
            vm.requestStopWithError().map_err(vz_error).err()
        } else {
            None
        }
    };
    if wait_stopped(vm, graceful_timeout).is_ok() {
        return Ok(());
    }
    let (sender, receiver) = mpsc::channel();
    let completion = RcBlock::new(move |error: *mut NSError| {
        let _ = sender.send(if error.is_null() {
            Ok(())
        } else {
            Err(io::Error::other(unsafe {
                format!("{:?}", (&*error).localizedDescription())
            }))
        });
    });
    unsafe {
        if vm.canStop() {
            vm.stopWithCompletionHandler(&completion);
        } else {
            return Err(graceful_error.unwrap_or_else(|| invalid("VM cannot be force-stopped")));
        }
    }
    wait_channel(receiver, Duration::from_secs(10)).map_err(|force_error| {
        if let Some(graceful_error) = graceful_error {
            io::Error::other(format!(
                "graceful stop request failed ({graceful_error}); force-stop failed ({force_error})"
            ))
        } else {
            force_error
        }
    })
}

fn wait_stopped(vm: &VZVirtualMachine, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        pump_run_loop();
        let state = unsafe { vm.state() };
        if matches!(state, VZVirtualMachineState::Stopped) {
            return Ok(());
        }
        if matches!(state, VZVirtualMachineState::Error) {
            return Err(io::Error::other("VM stopped with an error"));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out waiting for VM to stop",
    ))
}

fn wait_channel<T>(receiver: mpsc::Receiver<io::Result<T>>, timeout: Duration) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        pump_run_loop();
        match receiver.try_recv() {
            Ok(result) => return result,
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(io::Error::other("Virtualization callback disconnected"));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Virtualization operation timed out",
            ));
        }
    }
}

pub fn pump_run_loop() {
    unsafe {
        NSRunLoop::mainRunLoop().runMode_beforeDate(
            NSDefaultRunLoopMode,
            &NSDate::dateWithTimeIntervalSinceNow(0.05),
        );
    }
}

fn nsurl(path: &Path) -> io::Result<Retained<NSURL>> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let text = absolute
        .to_str()
        .ok_or_else(|| invalid("Virtualization paths must be UTF-8"))?;
    Ok(NSURL::fileURLWithPath(&NSString::from_str(text)))
}
fn vz_error(error: Retained<NSError>) -> io::Error {
    io::Error::other(format!("{:?}", error.localizedDescription()))
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
