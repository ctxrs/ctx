#!/usr/bin/env bash
set -euo pipefail

printf 'Rust toolchain: '
rustup show active-toolchain
rustc_version="$(rustc --version)"
if [[ "${rustc_version}" != "rustc 1.97.1 "* ]]; then
  printf 'rust-toolchain.toml requires Rust 1.97.1, found %s\n' "${rustc_version}" >&2
  exit 1
fi
rustup target add x86_64-pc-windows-msvc
rustup target list --installed | grep -Fx x86_64-pc-windows-msvc >/dev/null
command -v cargo-nextest >/dev/null 2>&1 || {
  printf 'cargo-nextest is required on the Windows agent image\n' >&2
  exit 127
}

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${CARGO_HOME:-${HOME}/.cargo}/ctx-windows-task-tests-target}"
mkdir -p "${CARGO_TARGET_DIR}"
printf 'CARGO_TARGET_DIR=%s\n' "${CARGO_TARGET_DIR}"

printf 'Running native Windows task-launcher and supervisor tests\n'
cargo nextest run -p ctx-task-launcher -p ctx-daemon-runtime -p ctx-daemon-application --no-fail-fast
