use std::{
    path::Path,
    sync::{
        Arc,
        mpsc::{self},
    },
    thread,
    time::Instant,
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::AnyThread;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop};
use objc2_virtualization::VZVirtualMachine;

use crate::{
    configuration::{
        LOGIN_ACTION_INPUT_CHUNK_BYTES, LOGIN_ACTION_INPUT_CHUNK_DELAY, LOGIN_EXPECT_TIMEOUT,
        SCRIPT_ACTION_TIMEOUT, SHARED_DIRECTORIES_TAG, START_TIMEOUT,
    },
    file_share::DirectoryShare,
    networking::PreparedNetworkBackend,
    provisioning::{
        LoginAction,
        vm::io::{OutputMonitor, VmInput, VmOutput, spawn_vm_io},
    },
};

mod configuration;
mod io;

use configuration::create_vm_configuration;
pub use io::create_pipe;

pub fn run_vm(
    disk_path: &Path,
    network_log_dir: Option<&Path>,
    login_actions: &[LoginAction],
    directory_shares: &[DirectoryShare],
    prepare_network_backend: impl Fn(Option<&Path>) -> PreparedNetworkBackend,
    cpu_count: usize,
    ram_bytes: u64,
) -> Result<String, Box<dyn std::error::Error>> {
    let (vm_reads_from, we_write_to) = create_pipe();
    let (we_read_from, vm_writes_to) = create_pipe();
    let (resize_reads_from, we_write_resize_to) = create_pipe();
    let mut prepared_network_backend = prepare_network_backend(network_log_dir);
    let config = create_vm_configuration(
        disk_path,
        directory_shares,
        &mut prepared_network_backend,
        vm_reads_from,
        vm_writes_to,
        resize_reads_from,
        cpu_count,
        ram_bytes,
    )?;

    let queue = DispatchQueue::main();

    let vm = unsafe {
        VZVirtualMachine::initWithConfiguration_queue(VZVirtualMachine::alloc(), &config, queue)
    };

    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let completion_handler = RcBlock::new(move |error: *mut NSError| {
        if error.is_null() {
            let _ = tx.send(Ok(()));
        } else {
            let err = unsafe { &*error };
            let _ = tx.send(Err(format!("{:?}", err.localizedDescription())));
        }
    });

    unsafe {
        vm.startWithCompletionHandler(&completion_handler);
    }

    let start_deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < start_deadline {
        unsafe {
            NSRunLoop::mainRunLoop().runMode_beforeDate(
                NSDefaultRunLoopMode,
                &NSDate::dateWithTimeIntervalSinceNow(0.1),
            )
        };

        match rx.try_recv() {
            Ok(result) => {
                result.map_err(|e| format!("Failed to start VM: {e}"))?;
                break;
            }
            Err(mpsc::TryRecvError::Empty) => continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("VM start channel disconnected".into());
            }
        }
    }

    if Instant::now() >= start_deadline {
        return Err("Timed out waiting for VM to start".into());
    }

    println!("VM booting...");

    let output_monitor = Arc::new(OutputMonitor::default());
    let io_ctx = spawn_vm_io(
        output_monitor.clone(),
        we_read_from,
        we_write_to,
        we_write_resize_to,
    );

    let mut all_login_actions = vec![
        LoginAction::Expect {
            text: "login: ".to_string(),
            timeout: LOGIN_EXPECT_TIMEOUT,
        },
        LoginAction::Send("root".to_string()),
        LoginAction::Expect {
            text: "~#".to_string(),
            timeout: LOGIN_EXPECT_TIMEOUT,
        },
        // Temporarily disable bash history and set commands starting with space to be ignored
        LoginAction::Send(" export HISTCONTROL=ignorespace".to_string()),
        LoginAction::Send(" unset HISTFILE".to_string()),
        // Our terminal is connected via /dev/hvc0 which Debian apparently keeps barebones.
        // We want sane terminal defaults like icrnl (translating carriage returns into newlines)
        LoginAction::Send(" stty -F /dev/hvc0 sane".to_string()),
        // In background, continuously read host terminal resizes sent over hvc1 and update hvc0.
        LoginAction::Send({
            // sorry for this nonsense, the string is so long it angers rustfmt =(
            const S: &str = " sh -c '(while IFS=\" \" read -r rows cols; do stty -F /dev/hvc0 rows \"$rows\" cols \"$cols\"; done) < /dev/hvc1 >/dev/null 2>&1 &'";
            S.to_string()
        }),
    ];

    if !directory_shares.is_empty() {
        all_login_actions.push(LoginAction::Send(" mkdir -p /mnt/shared".into()));
        all_login_actions.push(LoginAction::Send(format!(
            " mount -t virtiofs {SHARED_DIRECTORIES_TAG} /mnt/shared"
        )));

        for share in directory_shares {
            let staging = format!("/mnt/shared/{}", share.tag());
            let guest = share.guest.to_string_lossy();
            all_login_actions.push(LoginAction::Send(format!(" mkdir -p {guest}")));
            all_login_actions.push(LoginAction::Send(format!(
                " mount --bind {staging} {guest}"
            )));
        }
    }

    for a in login_actions {
        all_login_actions.push(a.clone());
    }

    let (vm_output_tx, vm_output_rx) = mpsc::channel::<VmOutput>();
    let login_actions_thread = spawn_login_actions_thread(
        all_login_actions,
        output_monitor.clone(),
        io_ctx.input_tx.clone(),
        vm_output_tx,
    );

    let mut last_state = None;
    let mut exit_result = Ok(());
    let request_stop = || unsafe {
        if vm.canRequestStop() {
            if let Err(err) = vm.requestStopWithError() {
                eprintln!("Failed to request VM stop: {err:?}");
            }
        } else if vm.canStop() {
            let handler = RcBlock::new(|_error: *mut NSError| {});
            vm.stopWithCompletionHandler(&handler);
        }
    };
    loop {
        unsafe {
            NSRunLoop::mainRunLoop().runMode_beforeDate(
                NSDefaultRunLoopMode,
                &NSDate::dateWithTimeIntervalSinceNow(0.2),
            )
        };

        let state = unsafe { vm.state() };
        if last_state != Some(state) {
            //eprintln!("[state] {:?}", state);
            last_state = Some(state);
        }
        match vm_output_rx.try_recv() {
            Ok(VmOutput::LoginActionTimeout { action, timeout }) => {
                exit_result = Err(format!(
                    "Login action ({action}) timed out after {timeout:?}; shutting down."
                ));
                request_stop();
                break;
            }
            Ok(VmOutput::LoginActionFailed { action, status }) => {
                exit_result = Err(format!(
                    "Login action ({action}) failed with exit code {status}"
                ));
                request_stop();
                break;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
        if state != objc2_virtualization::VZVirtualMachineState::Running {
            //eprintln!("VM stopped with state: {:?}", state);
            break;
        }
    }

    let _ = login_actions_thread.join();

    io_ctx.shutdown();

    let output = output_monitor.snapshot();
    exit_result?;
    Ok(output)
}

fn spawn_login_actions_thread(
    login_actions: Vec<LoginAction>,
    output_monitor: Arc<OutputMonitor>,
    input_tx: mpsc::Sender<VmInput>,
    vm_output_tx: mpsc::Sender<VmOutput>,
) -> thread::JoinHandle<()> {
    fn send_text(input_tx: &mpsc::Sender<VmInput>, mut text: String) {
        // Type the newline so the command is actually submitted.
        text.push('\n');
        // Send text to VM in chunks so that we don't overrun its input buffer.
        for chunk in text.as_bytes().chunks(LOGIN_ACTION_INPUT_CHUNK_BYTES) {
            input_tx
                .send(VmInput::Bytes(chunk.to_vec()))
                .expect("failed to send login action to VM input thread");
            thread::sleep(LOGIN_ACTION_INPUT_CHUNK_DELAY);
        }
    }

    thread::spawn(move || {
        for (index, a) in login_actions.into_iter().enumerate() {
            match a {
                LoginAction::Expect { text, timeout } => {
                    if !output_monitor.wait_for_text(&text, timeout) {
                        let _ = vm_output_tx.send(VmOutput::LoginActionTimeout {
                            action: format!("expect '{text}'"),
                            timeout,
                        });
                        return;
                    }
                }
                LoginAction::Send(text) => {
                    send_text(&input_tx, text);
                }
                LoginAction::Script { name, content } => {
                    let id = format!("script_{index}");
                    let (command, status_marker) = script_command_and_status_marker(&id, &content);
                    send_text(&input_tx, command);
                    match output_monitor.wait_for_line_after(&status_marker, SCRIPT_ACTION_TIMEOUT)
                    {
                        None => {
                            let _ = vm_output_tx.send(VmOutput::LoginActionTimeout {
                                action: format!("script '{name}'"),
                                timeout: SCRIPT_ACTION_TIMEOUT,
                            });
                            return;
                        }
                        Some(status) => {
                            let status = status.trim().parse().unwrap_or(u8::MAX);
                            if status != 0 {
                                let _ = vm_output_tx.send(VmOutput::LoginActionFailed {
                                    action: format!("script '{name}'"),
                                    status,
                                });
                                return;
                            }
                        }
                    }
                }
            }
        }
    })
}

fn script_command_and_status_marker(id: &str, script: &str) -> (String, String) {
    let marker = "VIBE_SCRIPT_EOF";
    let guest_dir = "/tmp/vibe-scripts";
    let guest_path = format!("{guest_dir}/{id}.sh");
    let status_marker = format!("VIBE_SCRIPT_STATUS_{id}");

    // Run the script with stdin from /dev/null so long-running tools spawned by
    // the script cannot consume queued wrapper lines before the parent shell
    // sees them. Print a leading newline before the marker so terminal echo and
    // control sequences cannot merge the echoed printf command with the marker
    // line that wait_for_line_after expects. Reactivate mise after each
    // successful script so later scripts can use newly installed commands.
    let command = format!(
        " mkdir -p {guest_dir}\n\
cat >{guest_path} <<'{marker}'\n\
{script}\n\
{marker}\n\
chmod +x {guest_path}\n\
{guest_path} </dev/null\n\
status=$?\n\
if [ \"$status\" -eq 0 ] && [ -x \"$HOME/.local/bin/mise\" ]; then\n\
eval \"$(\"$HOME/.local/bin/mise\" activate bash)\"\n\
fi\n\
printf '\\n%s\\n%s\\n' '{status_marker}' \"$status\""
    );

    (command, status_marker)
}
