use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CTX_TASK_LAUNCHER");
    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }

    if let Some(path) = env::var_os("CTX_TASK_LAUNCHER") {
        let path = PathBuf::from(path);
        let path_text = path
            .to_str()
            .expect("CTX_TASK_LAUNCHER must be valid Unicode");
        assert!(
            !path_text.chars().any(char::is_control),
            "CTX_TASK_LAUNCHER must not contain control characters"
        );
        assert!(
            fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()),
            "CTX_TASK_LAUNCHER must name an existing regular file: {}",
            path.display()
        );
        println!("cargo:rerun-if-changed={path_text}");
        println!("cargo:rustc-env=CTX_TASK_LAUNCHER={path_text}");
        return;
    }

    for input in [
        "../ctx-task-launcher",
        "../../Cargo.toml",
        "../../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    let target = env::var("TARGET").unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("launcher-target");
    // The outer Cargo process holds its target directory lock while this runs,
    // so use a private target directory and avoid wrappers that may recurse
    // into the outer build.
    let status = Command::new(env::var_os("CARGO").unwrap())
        .env("CARGO_TARGET_DIR", &out)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .args([
            "build",
            "--locked",
            "--release",
            "-p",
            "ctx-task-launcher",
            "--target",
            &target,
            "--target-dir",
        ])
        .arg(&out)
        .status()
        .expect("run Cargo for the Windows task launcher");
    assert!(
        status.success(),
        "failed to build the Windows task launcher"
    );
    let launcher = out.join(target).join("release/ctx-task-launcher.exe");
    println!("cargo:rustc-env=CTX_TASK_LAUNCHER={}", launcher.display());
}
