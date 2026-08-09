use std::fs;
use std::path::Path;

use crate::configuration::{
    BYTES_PER_MB, DEFAULT_DISK_GB, DEFAULT_EXPECT_TIMEOUT, PROVISION_SUCCESS_MARKER,
};
use crate::file_share::DirectoryShare;
use crate::networking::PreparedNetworkBackend;
use crate::provisioning::{LoginAction, run_vm};
use crate::shell::shell_single_quote;
use crate::{BUILTIN_PROVISION_SCRIPTS, ProvisionScript};

#[allow(clippy::too_many_arguments)]
pub fn provision_image(
    base_raw: &Path,
    image_raw: &Path,
    replace: bool,
    extra_scripts: &[ProvisionScript],
    directory_shares: &[DirectoryShare],
    prepare_network_backend: impl Fn(Option<&Path>) -> PreparedNetworkBackend,
    cpu_count: usize,
    ram_bytes: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let image_name = image_raw
        .file_stem()
        .expect("image path has a file name")
        .to_string_lossy();
    if image_raw.exists() && !replace {
        return Err(format!(
            "Image '{image_name}' already exists at {}; pass --replace to overwrite it",
            image_raw.display()
        )
        .into());
    }

    let image_dir = image_raw
        .parent()
        .expect("image path has a parent directory");
    fs::create_dir_all(image_dir)?;

    let tmp_raw = image_dir.join(format!("{image_name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_raw);

    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        println!("Provisioning image '{image_name}'");

        fs::copy(base_raw, &tmp_raw)?;

        let desired_size = DEFAULT_DISK_GB * 1024 * BYTES_PER_MB;
        let current_size = fs::metadata(&tmp_raw)?.len();
        if current_size < desired_size {
            fs::OpenOptions::new()
                .write(true)
                .open(&tmp_raw)?
                .set_len(desired_size)?;
        }

        let scripts: Vec<&ProvisionScript> = std::iter::once(
            BUILTIN_PROVISION_SCRIPTS
                .iter()
                .find(|script| script.name == "base")
                .expect("base provisioning script is bundled"),
        )
        .chain(extra_scripts.iter())
        .collect();

        let mut login_actions = Vec::new();

        let script_names = scripts
            .iter()
            .map(|script| script.name.as_ref())
            .collect::<Vec<_>>()
            .join("\n");

        login_actions.push(LoginAction::Send(format!(
            " export VIBE_PROVISION_IMAGE='{}'\n\
export VIBE_PROVISION_BASE='{}'\n\
export VIBE_GIT_SHA='{}'\n\
export VIBE_BUILD_DATE='{}'\n\
export VIBE_PROVISION_SCRIPTS='{}'",
            shell_single_quote(&image_name),
            shell_single_quote(&base_raw.to_string_lossy()),
            env!("GIT_SHA"),
            env!("BUILD_DATE"),
            shell_single_quote(&script_names)
        )));

        for script in scripts {
            login_actions.push(LoginAction::Script {
                name: script.name.to_string(),
                content: script.content.to_string(),
            });
        }

        login_actions.push(LoginAction::Send(format!(
            " echo {PROVISION_SUCCESS_MARKER}"
        )));
        login_actions.push(LoginAction::Expect {
            text: PROVISION_SUCCESS_MARKER.to_string(),
            timeout: DEFAULT_EXPECT_TIMEOUT,
        });
        login_actions.push(LoginAction::Send(
            " systemctl poweroff; sleep 100".to_string(),
        ));

        run_vm(
            &tmp_raw,
            None,
            &login_actions,
            directory_shares,
            prepare_network_backend,
            cpu_count,
            ram_bytes,
        )?;

        fs::rename(&tmp_raw, image_raw)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_raw);
    }

    result
}
