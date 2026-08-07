use std::{env, fs, path::PathBuf, process::Command};

fn run(cmd: &mut Command) {
    let status = cmd
        .status()
        .unwrap_or_else(|_| panic!("failed to run {cmd:?}"));
    assert!(status.success(), "command failed: {cmd:?}");
}

fn provenance_env(name: &str) -> Option<String> {
    match env::var(name) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => panic!("{name} must be valid UTF-8"),
    }
}

fn command_text(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = std::str::from_utf8(&output.stdout).ok()?.trim();
    if value.is_empty() || value.contains(['\n', '\r', '\0']) {
        return None;
    }
    Some(value.to_owned())
}

fn git_sha(manifest_dir: &std::path::Path) -> Option<String> {
    let mut command = Command::new("git");
    command
        .current_dir(manifest_dir)
        .args(["rev-parse", "--short", "HEAD"]);
    command_text(&mut command).and_then(|sha| validate_sha_optional(&sha).then_some(sha))
}

fn track_git_inputs(manifest_dir: &std::path::Path) {
    let mut head = Command::new("git");
    head.current_dir(manifest_dir)
        .args(["rev-parse", "--git-path", "HEAD"]);
    if let Some(path) = command_text(&mut head) {
        println!("cargo:rerun-if-changed={path}");
    }
    let mut reference = Command::new("git");
    reference
        .current_dir(manifest_dir)
        .args(["symbolic-ref", "-q", "HEAD"]);
    if let Some(reference) = command_text(&mut reference) {
        let mut path = Command::new("git");
        path.current_dir(manifest_dir)
            .args(["rev-parse", "--git-path", &reference]);
        if let Some(path) = command_text(&mut path) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

fn validate_sha_optional(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_sha(value: &str) -> &str {
    assert!(
        validate_sha_optional(value),
        "VIBER_GIT_SHA must contain 7 to 64 hexadecimal characters"
    );
    value
}

fn validate_date(value: &str) -> &str {
    let bytes = value.as_bytes();
    assert!(
        bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-',
        "VIBER_BUILD_DATE must use YYYY-MM-DD"
    );
    let year: u32 = value[0..4].parse().expect("invalid VIBER_BUILD_DATE year");
    let month: u32 = value[5..7].parse().expect("invalid VIBER_BUILD_DATE month");
    let day: u32 = value[8..10].parse().expect("invalid VIBER_BUILD_DATE day");
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    assert!(day != 0 && day <= days, "invalid VIBER_BUILD_DATE day");
    value
}

fn date_from_epoch(value: &str) -> String {
    let seconds: i64 = value
        .parse()
        .expect("SOURCE_DATE_EPOCH must be a non-negative integer");
    assert!(seconds >= 0, "SOURCE_DATE_EPOCH must be non-negative");
    let z = seconds / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    assert!(
        (0..=9999).contains(&year),
        "SOURCE_DATE_EPOCH date is out of range"
    );
    format!("{year:04}-{month:02}-{day:02}")
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(viber_bundled_usernet)");
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let host = env::var("HOST").unwrap_or_default();
    let target = env::var("TARGET").unwrap();

    // Build and embed viber-usernet only for the supported production target.
    // Unsupported targets keep the host-independent library available, but never
    // receive an empty helper that could be mistaken for a usable NAT backend.
    if host.contains("apple-darwin") && target == "aarch64-apple-darwin" {
        let usernet_dir = manifest_dir.join("helpers/viber-usernet");
        let usernet_helper_path = out_dir.join("viber-usernet");

        let mut go = Command::new("go");
        go.current_dir(&usernet_dir)
            .env("CGO_ENABLED", "1")
            .env("GOOS", "darwin")
            .env("GOARCH", "arm64")
            .args(["build", "-trimpath", "-ldflags", "-w -s", "-o"])
            .arg(&usernet_helper_path)
            .arg(".");
        run(&mut go);

        println!(
            "cargo:rustc-env=BUNDLED_USERNET_HELPER_PATH={}",
            usernet_helper_path.display()
        );
        println!("cargo:rustc-cfg=viber_bundled_usernet");

        for entry in fs::read_dir(&usernet_dir)
            .expect("read viber-usernet dir")
            .flatten()
        {
            let path = entry.path();
            if let Some("go" | "mod" | "sum") = path.extension().and_then(|e| e.to_str()) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    println!("cargo:rerun-if-env-changed=TARGET");

    {
        let provisioning_dir = manifest_dir.join("provisioning");
        println!("cargo:rerun-if-changed={}", provisioning_dir.display());
        let mut scripts: Vec<_> = fs::read_dir(&provisioning_dir)
            .expect("read provisioning dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("sh"))
            .collect();
        scripts.sort();

        let mut generated = String::from(
            r#"
#[derive(Clone)]
struct ProvisionScript {
    name: std::borrow::Cow<'static, str>,
    description: std::borrow::Cow<'static, str>,
    content: std::borrow::Cow<'static, str>,
}

const BUILTIN_PROVISION_SCRIPTS: &[ProvisionScript] = &[
"#,
        );
        for path in scripts {
            println!("cargo:rerun-if-changed={}", path.display());
            let name = path.file_stem().unwrap();
            let content = fs::read_to_string(&path).expect("read provisioning script");
            let description = content
                .lines()
                .nth(1)
                .map(|line| line.trim_start_matches('#').trim())
                .unwrap_or("")
                .to_string();
            generated.push_str(&format!(
                "    ProvisionScript {{ name: std::borrow::Cow::Borrowed({:?}), description: std::borrow::Cow::Borrowed({:?}), content: std::borrow::Cow::Borrowed(include_str!({:?})) }},\n",
                name,
                description,
                path.display(),
            ));
        }
        generated.push_str("];");
        fs::write(out_dir.join("provisioning.rs"), generated).expect("write provisioning.rs");
    }

    // Expose deterministic provenance. Explicit environment values win; Git is
    // used only for the SHA, and dates never fall back to the wall clock.
    {
        for name in ["VIBER_GIT_SHA", "VIBER_BUILD_DATE", "SOURCE_DATE_EPOCH"] {
            println!("cargo:rerun-if-env-changed={name}");
        }
        track_git_inputs(&manifest_dir);
        let sha = provenance_env("VIBER_GIT_SHA")
            .map(|value| validate_sha(&value).to_owned())
            .unwrap_or_else(|| git_sha(&manifest_dir).unwrap_or_else(|| "unknown".into()));
        let build_date = match provenance_env("VIBER_BUILD_DATE") {
            Some(value) => validate_date(&value).to_owned(),
            None => provenance_env("SOURCE_DATE_EPOCH")
                .map(|value| date_from_epoch(&value))
                .unwrap_or_else(|| "unknown".into()),
        };

        println!("cargo:rustc-env=GIT_SHA={sha}");
        println!("cargo:rustc-env=BUILD_DATE={build_date}");
    }
}
