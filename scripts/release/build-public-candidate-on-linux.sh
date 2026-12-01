#!/usr/bin/env bash
set -euo pipefail

readonly RUST_VERSION="1.97.1"
readonly RUST_COMMIT="8bab26f4f68e0e26f0bb7960be334d5b520ea452"
readonly ZIG_VERSION="0.15.2"
readonly ZIG_SHA256="02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239"
readonly CARGO_ZIGBUILD_VERSION="0.23.0"
readonly RCODESIGN_VERSION="0.29.0"
readonly RCODESIGN_SHA256="dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002"
readonly JSIGN_VERSION="7.5"
readonly JSIGN_SHA256="602a51c3545a6dc4fb99bd2ea7152b26d1345916d0c93ddfbd5936cb735af91c"
readonly JSIGN_URL="https://github.com/ebourg/jsign/releases/download/7.5/jsign-7.5.jar"
readonly TOMLI_VERSION="2.0.1"
readonly TOMLI_SHA256="939de3e7a6161af0c887ef91b7d41a53e7c5a1ca976325f429cb46ea9bc30ecc"
readonly FACTORY_INPUTS="contracts/release-factory-inputs-v1.json"

usage() {
  cat >&2 <<'USAGE'
Usage: scripts/release/build-public-candidate-on-linux.sh [OPTIONS]

Builds the selected public ctx CLI binaries on Linux x86_64 and writes one Core
candidate directory. By default all five targets are selected. Native platform
jobs validate these exact bytes; they do not rebuild them.

Options:
  --source-commit SHA      Required clean source commit (default: HEAD)
  --output-dir DIR         Candidate directory (default: target/public-cli-artifacts)
  --work-dir DIR           Compilation and scratch root (default: CTX_RELEASE_WORK_ROOT or target)
  --toolchain-dir DIR      Verified tool cache (default: WORK_DIR/release-toolchain)
  --targets ID[,ID...]     Build selected target IDs; repeat for more (default: all)
  --macos-sdk PATH         Licensed regular macOS SDK archive matching the public pin
  --jobs N                 Cargo jobs per target (default: 2)
  --build-parallelism N    Concurrent target builds (default: 2)
  --diagnostic-unsigned    Build and inspect, but do not sign or emit releasable manifests
  --legacy-compatible     Size-optimized full-feature bridge with compact grammars/tokenizer

--legacy-compatible retains all languages and features but trades grammar parsing
speed and tokenizer initialization time/memory for a binary below the legacy
128 MiB limit. Normal releases keep upstream tables, raw tokenizer assets, and
their normal optimization profile.

Official mode requires CTX_OSV_SCANNER, CTX_OSV_DATABASE_DIR,
CTX_OSV_DATABASE_METADATA, and the Ubuntu 24.04 x86_64 host declared in
contracts/release-factory-inputs-v1.json. Selecting a macOS target also
requires --macos-sdk; official macOS selection signs and notarizes those
selected binaries. Official Windows selection applies Azure Artifact Signing
on this Linux host before checksums and manifests are sealed. A filtered
candidate is non-promotable. Semantic models and runtime transports are
constructed only by the separate Semantic release graph; this factory never
constructs or seals them.
The host may be a direct installation, VM, container, or Buildkite image.
USAGE
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

sha256_file() {
  sha256sum "$1" | awk '{print $1}'
}

verify_sha256() {
  local path="$1" expected="$2" actual
  actual="$(sha256_file "${path}")"
  [[ "${actual}" == "${expected}" ]] || \
    die "SHA-256 mismatch for ${path}: expected ${expected}, got ${actual}"
}

download_verified() {
  local url="$1" expected="$2" output="$3" temporary
  temporary="${output}.tmp.$$"
  mkdir -p "$(dirname "${output}")"
  if [[ -f "${output}" ]]; then
    verify_sha256 "${output}" "${expected}"
    return
  fi
  rm -f "${temporary}"
  curl --fail --location --retry 4 --retry-all-errors --silent --show-error \
    "${url}" --output "${temporary}"
  verify_sha256 "${temporary}" "${expected}"
  mv "${temporary}" "${output}"
}

source_commit=""
output_dir="target/public-cli-artifacts"
toolchain_dir=""
work_dir="${CTX_RELEASE_WORK_ROOT:-target}"
macos_sdk_input="${CTX_MACOS_SDK_ROOT:-}"
cargo_jobs="${CTX_RELEASE_CARGO_JOBS:-2}"
build_parallelism="${CTX_RELEASE_BUILD_PARALLELISM:-2}"
target_specs=()
official=1
legacy_compatible=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --source-commit) shift; source_commit="${1:-}" ;;
    --output-dir) shift; output_dir="${1:-}" ;;
    --toolchain-dir) shift; toolchain_dir="${1:-}" ;;
    --work-dir) shift; work_dir="${1:-}" ;;
    --targets)
      shift
      [[ $# -gt 0 ]] || die "--targets requires at least one target ID"
      target_specs+=("$1")
      ;;
    --macos-sdk) shift; macos_sdk_input="${1:-}" ;;
    --jobs) shift; cargo_jobs="${1:-}" ;;
    --build-parallelism) shift; build_parallelism="${1:-}" ;;
    --diagnostic-unsigned) official=0 ;;
    --legacy-compatible) legacy_compatible=1 ;;
    -h|--help) usage; exit 0 ;;
    *) usage; exit 2 ;;
  esac
  shift
done
cargo_feature_args=()
if [[ "${legacy_compatible}" == "1" ]]; then
  cargo_feature_args=(--features ctx/compact-tokenizer)
fi
[[ "${cargo_jobs}" =~ ^[1-9][0-9]*$ ]] || die "--jobs must be positive"
[[ "${build_parallelism}" =~ ^[1-9][0-9]*$ ]] || die "--build-parallelism must be positive"

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "${repo_root}"
[[ -n "${work_dir}" && "${work_dir}" != -* ]] || die "--work-dir is required"
[[ "${work_dir}" == /* ]] || work_dir="${repo_root}/${work_dir}"
toolchain_dir="${toolchain_dir:-${work_dir}/release-toolchain}"
[[ "${toolchain_dir}" == /* ]] || toolchain_dir="${repo_root}/${toolchain_dir}"
export CTX_RELEASE_WORK_ROOT="${work_dir}"
mkdir -p "${work_dir}/tmp"
export TMPDIR="${work_dir}/tmp"
[[ "$(uname -s)" == "Linux" ]] || die "release factory requires Linux"
case "$(uname -m)" in x86_64|amd64) ;; *) die "release factory requires x86_64" ;; esac
require_command python3
all_target_ids_text="$(python3 scripts/public-cli-release-targets.py targets --field id)" || \
  die "public CLI release-target matrix is unavailable"
mapfile -t all_target_ids <<<"${all_target_ids_text}"
[[ "${#all_target_ids[@]}" -gt 0 && -n "${all_target_ids[0]}" ]] || \
  die "public CLI release-target matrix has no targets"
declare -A known_target_ids=()
for target_id in "${all_target_ids[@]}"; do
  known_target_ids["${target_id}"]=1
done
target_ids=()
declare -A selected_target_ids=()
if [[ "${#target_specs[@]}" == "0" ]]; then
  target_ids=("${all_target_ids[@]}")
else
  for target_spec in "${target_specs[@]}"; do
    if [[ "${target_spec}" == "all" ]]; then
      [[ "${#target_specs[@]}" == "1" ]] || \
        die "--targets all cannot be combined with target IDs"
      target_ids=("${all_target_ids[@]}")
      break
    fi
    [[ "${target_spec}" != ,* && "${target_spec}" != *, && "${target_spec}" != *,,* ]] || \
      die "--targets contains an empty target ID"
    IFS=',' read -r -a requested_target_ids <<<"${target_spec}"
    for target_id in "${requested_target_ids[@]}"; do
      [[ -n "${target_id}" ]] || die "--targets contains an empty target ID"
      [[ -n "${known_target_ids[${target_id}]+present}" ]] || \
        die "unsupported release target: ${target_id}"
      [[ -z "${selected_target_ids[${target_id}]+present}" ]] || \
        die "duplicate release target: ${target_id}"
      selected_target_ids["${target_id}"]=1
      target_ids+=("${target_id}")
    done
  done
  [[ "${#target_ids[@]}" -gt 0 ]] || die "--targets selected no targets"
fi
needs_macos=0
needs_windows=0
for target_id in "${target_ids[@]}"; do
  [[ "${target_id}" == macos-* ]] && needs_macos=1
  [[ "${target_id}" == windows-x64 ]] && needs_windows=1
done
selection_complete=1
if [[ "${#target_ids[@]}" != "${#all_target_ids[@]}" ]]; then
  selection_complete=0
else
  for target_id in "${all_target_ids[@]}"; do
    if [[ "${#target_specs[@]}" == "0" || "${target_specs[0]}" == "all" ]]; then
      break
    fi
    [[ -n "${selected_target_ids[${target_id}]+present}" ]] || {
      selection_complete=0
      break
    }
  done
fi
source_commit="${source_commit:-$(git rev-parse --verify HEAD^{commit})}"
[[ "${source_commit}" =~ ^[0-9a-f]{40}$ && ! "${source_commit}" =~ ^0{40}$ ]] || \
  die "source commit must be nonzero lowercase 40-hex"
[[ "$(git rev-parse --verify HEAD^{commit})" == "${source_commit}" ]] || \
  die "factory checkout does not match --source-commit"
[[ -z "$(git status --porcelain=v1 --untracked-files=all)" ]] || \
  die "official release factory requires a clean checkout"

factory_input_json="$(cat "${FACTORY_INPUTS}")" || die "factory input contract is unavailable"
factory_host_arch="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["linux_host"]["arch"])' <<<"${factory_input_json}")"
factory_host_authority="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["linux_host"]["authority"])' <<<"${factory_input_json}")"
factory_host_os_id="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["linux_host"]["os_id"])' <<<"${factory_input_json}")"
factory_host_os_version="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["linux_host"]["os_version"])' <<<"${factory_input_json}")"
macos_sdk_authority=""
macos_sdk_expected_size=""
macos_sdk_expected_sha256=""
if [[ "${needs_macos}" == "1" ]]; then
  macos_sdk_authority="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["macos_sdk"]["authority"])' <<<"${factory_input_json}")"
  macos_sdk_expected_size="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["macos_sdk"]["archive_size_bytes"])' <<<"${factory_input_json}")"
  macos_sdk_expected_sha256="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["macos_sdk"]["archive_sha256"])' <<<"${factory_input_json}")"
  [[ "${macos_sdk_authority}" =~ ^[a-z0-9.-]+$ ]] || die "factory SDK authority is malformed"
  [[ "${macos_sdk_expected_size}" =~ ^[1-9][0-9]*$ ]] || die "factory SDK size is malformed"
  [[ "${macos_sdk_expected_sha256}" =~ ^[0-9a-f]{64}$ ]] || die "factory SDK digest is malformed"
fi
[[ "${factory_host_arch}" == "x86_64" ]] || die "factory host architecture is malformed"
[[ "${factory_host_authority}" =~ ^[a-z0-9._-]+$ ]] || die "factory host authority is malformed"
[[ "${factory_host_os_id}" == "ubuntu" ]] || die "factory host OS identity is malformed"
[[ "${factory_host_os_version}" =~ ^[0-9]+\.[0-9]+$ ]] || die "factory host OS version is malformed"
factory_host_os="${factory_host_os_id}-${factory_host_os_version}-${factory_host_arch}"

for command_name in cargo cat curl file git install llvm-objdump llvm-readobj llvm-strip patch \
  python3 rustc rustup sha256sum tar xz; do
  require_command "${command_name}"
done
if [[ "${official}" == "1" && "${needs_macos}" == "1" ]]; then
  require_command openssl
fi
if [[ "${official}" == "1" && "${needs_windows}" == "1" ]]; then
  require_command java
fi
rust_release="$(rustc --version --verbose | sed -n 's/^release: //p')"
rust_commit="$(rustc --version --verbose | sed -n 's/^commit-hash: //p')"
[[ "${rust_release}" == "${RUST_VERSION}" && "${rust_commit}" == "${RUST_COMMIT}" ]] || \
  die "rustc must be pinned ${RUST_VERSION} (${RUST_COMMIT})"
rust_version="$(rustc --version)"
builder_authority="${CTX_RELEASE_BUILDER_AUTHORITY:-${factory_host_authority}}"
inspector_authority="${CTX_RELEASE_INSPECTOR_AUTHORITY:-ctx-release-static-llvm-v1}"
inspector_tool="$(llvm-readobj --version | head -n 1)"
[[ -n "${builder_authority}" && -n "${inspector_authority}" && -n "${inspector_tool}" ]] || \
  die "factory evidence authorities must be non-empty"

mkdir -p "${toolchain_dir}"
tomli_dir="${toolchain_dir}/python-tomli-${TOMLI_VERSION}-site-packages"
tomli_wheel="${toolchain_dir}/tomli-${TOMLI_VERSION}-py3-none-any.whl"
download_verified \
  "https://files.pythonhosted.org/packages/97/75/10a9ebee3fd790d20926a90a2547f0bf78f371b2f13aa822c759680ca7b9/tomli-${TOMLI_VERSION}-py3-none-any.whl" \
  "${TOMLI_SHA256}" "${tomli_wheel}"
if [[ ! -f "${tomli_dir}/tomli/__init__.py" ]]; then
  tomli_temporary="$(mktemp -d "${toolchain_dir}/python-tomli.XXXXXX")"
  python3 -m zipfile -e "${tomli_wheel}" "${tomli_temporary}"
  [[ -f "${tomli_temporary}/tomli/__init__.py" ]] || \
    die "tomli wheel has an unexpected layout"
  mv "${tomli_temporary}" "${tomli_dir}"
fi
python_with_tomli=(env "PYTHONPATH=${tomli_dir}" python3 -S)
[[ "$("${python_with_tomli[@]}" -c 'import tomli; print(tomli.__version__)')" == "${TOMLI_VERSION}" ]] || \
  die "tomli version mismatch"

zig_dir="${toolchain_dir}/zig-x86_64-linux-${ZIG_VERSION}"
if [[ ! -x "${zig_dir}/zig" ]]; then
  zig_archive="${toolchain_dir}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz"
  download_verified \
    "https://ziglang.org/download/${ZIG_VERSION}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz" \
    "${ZIG_SHA256}" "${zig_archive}"
  tar -C "${toolchain_dir}" -xf "${zig_archive}"
fi
export PATH="${zig_dir}:${PATH}"
[[ "$(zig version)" == "${ZIG_VERSION}" ]] || die "Zig version mismatch"

if ! cargo install --list | grep -Fqx "cargo-zigbuild v${CARGO_ZIGBUILD_VERSION}:"; then
  if [[ "${CTX_RELEASE_ALLOW_TOOL_INSTALL:-0}" != "1" ]]; then
    die "cargo-zigbuild ${CARGO_ZIGBUILD_VERSION} is required (set CTX_RELEASE_ALLOW_TOOL_INSTALL=1 to install it)"
  fi
  cargo install cargo-zigbuild --version "${CARGO_ZIGBUILD_VERSION}" --locked
fi
cargo_zigbuild_resolution="$(python3 scripts/release/resolve-cargo-zigbuild.py \
  --expected-version "${CARGO_ZIGBUILD_VERSION}")"
cargo_zigbuild_bin="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["path"])' \
  <<<"${cargo_zigbuild_resolution}")"
cargo_zigbuild_observed_version="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["observed_version"])' \
  <<<"${cargo_zigbuild_resolution}")"

if [[ "${official}" == "1" && "${needs_macos}" == "1" ]]; then
  rcodesign_dir="${toolchain_dir}/apple-codesign-${RCODESIGN_VERSION}-x86_64-unknown-linux-musl"
  if [[ ! -x "${rcodesign_dir}/rcodesign" ]]; then
    rcodesign_archive="${toolchain_dir}/apple-codesign-${RCODESIGN_VERSION}-x86_64-unknown-linux-musl.tar.gz"
    download_verified \
      "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign/${RCODESIGN_VERSION}/apple-codesign-${RCODESIGN_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
      "${RCODESIGN_SHA256}" "${rcodesign_archive}"
    mkdir -p "${rcodesign_dir}"
    tar -C "${rcodesign_dir}" -xzf "${rcodesign_archive}"
    nested_rcodesign="${rcodesign_dir}/apple-codesign-${RCODESIGN_VERSION}-x86_64-unknown-linux-musl/rcodesign"
    [[ -x "${nested_rcodesign}" ]] || die "rcodesign archive has an unexpected layout"
    mv "${nested_rcodesign}" "${rcodesign_dir}/rcodesign"
  fi
  export PATH="${rcodesign_dir}:${PATH}"
  rcodesign --version | grep -F "${RCODESIGN_VERSION}" >/dev/null || \
    die "rcodesign version mismatch"
fi

jsign_jar=""
if [[ "${official}" == "1" && "${needs_windows}" == "1" ]]; then
  jsign_jar="${toolchain_dir}/jsign-${JSIGN_VERSION}.jar"
  download_verified "${JSIGN_URL}" "${JSIGN_SHA256}" "${jsign_jar}"
  export CTX_WINDOWS_JSIGN_JAR="${jsign_jar}"
  scripts/run-windows-release-signing.sh --preflight
fi

macos_sdk_root=""
sdk_cleanup=""
macos_sdk_sha256=""
if [[ "${needs_macos}" == "1" ]]; then
  if [[ -n "${macos_sdk_input}" ]]; then
    [[ "${macos_sdk_input}" == /* ]] || macos_sdk_input="${repo_root}/${macos_sdk_input}"
    if [[ -f "${macos_sdk_input}" && ! -L "${macos_sdk_input}" ]]; then
      sdk_cleanup="$(mktemp -d "${TMPDIR:-/tmp}/ctx-macos-sdk.XXXXXX")"
      trap 'rm -rf "${sdk_cleanup:-}"' EXIT
      sdk_archive="${sdk_cleanup}/MacOSX.sdk.archive"
      install -m 0600 -- "${macos_sdk_input}" "${sdk_archive}"
      [[ "$(stat -c '%s' "${sdk_archive}")" == "${macos_sdk_expected_size}" ]] || \
        die "macOS SDK archive size mismatch: expected ${macos_sdk_expected_size}"
      verify_sha256 "${sdk_archive}" "${macos_sdk_expected_sha256}"
      sdk_extract="${sdk_cleanup}/extracted"
      mkdir -p "${sdk_extract}"
      tar --warning=no-unknown-keyword -C "${sdk_extract}" -xf "${sdk_archive}"
      mapfile -t sdk_matches < <(find "${sdk_extract}" -type d -name 'MacOSX*.sdk' -print)
      [[ "${#sdk_matches[@]}" == "1" ]] || die "macOS SDK archive must contain exactly one MacOSX*.sdk"
      macos_sdk_root="${sdk_matches[0]}"
    else
      die "macOS SDK input must be a regular archive"
    fi
  fi
  [[ -n "${macos_sdk_root}" && -d "${macos_sdk_root}/System/Library/Frameworks" ]] || \
    die "--macos-sdk must provide a complete MacOSX SDK"
  macos_sdk_sha256="${macos_sdk_expected_sha256}"
fi

selected_triples=()
for target_id in "${target_ids[@]}"; do
  target_values="$(python3 scripts/public-cli-release-targets.py shell "${target_id}")"
  eval "${target_values}"
  selected_triples+=("${CTX_PUBLIC_TARGET_TRIPLE}")
done
for triple in "${selected_triples[@]}"; do
  rustup target list --installed | grep -Fx "${triple}" >/dev/null || \
    die "Rust target ${triple} is not installed"
done

if [[ "${official}" == "1" ]]; then
  . /etc/os-release
  [[ "${ID:-}" == "${factory_host_os_id}" \
    && "${VERSION_ID:-}" == "${factory_host_os_version}" ]] || \
    die "official release factory requires Ubuntu ${factory_host_os_version}"
  [[ "${builder_authority}" == "${factory_host_authority}" ]] || \
    die "official release factory builder authority does not match its input contract"
  for required_name in \
    CTX_OSV_SCANNER CTX_OSV_DATABASE_DIR CTX_OSV_DATABASE_METADATA; do
    [[ -n "${!required_name:-}" ]] || die "official release requires ${required_name}"
  done
fi

mkdir -p "$(dirname "${output_dir}")"
[[ ! -e "${output_dir}" ]] || die "output directory already exists: ${output_dir}"
stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/ctx-linux-release-factory.XXXXXX")"
pids=()
cleanup() {
  # Other targets can still be reading shared inputs after one build fails.
  local pid
  for pid in "${pids[@]}"; do wait "$pid" || true; done
  rm -rf "${stage_dir:-}" "${sdk_cleanup:-}" >/dev/null 2>&1 || true
}
trap cleanup EXIT
artifact_stage="${stage_dir}/artifacts"
mkdir -p "${artifact_stage}"
notify_source=""
if [[ "${needs_macos}" == "1" ]]; then
  # Cargo paths overrides preserve the locked graph. Bazel applies this exact
  # patch too; never modify the shared registry cache to obtain parity.
  notify_archive="${toolchain_dir}/notify-9.0.0-rc.4.crate"
  download_verified "https://static.crates.io/crates/notify/notify-9.0.0-rc.4.crate" \
    "b44b771d4dd781ef14c84078693e67495da6b47f609f72e8a4da8420a861240e" "${notify_archive}"
  notify_source="$(python3 scripts/release/notify_source.py \
    --archive "${notify_archive}" --output "${stage_dir}/notify")"
fi
compact_grammar_source=""
if [[ "${legacy_compatible}" == "1" ]]; then
  grammar_archives="${stage_dir}/grammar-archives"
  mkdir -p "${grammar_archives}"
  grammar_archive_pins="$(python3 -B scripts/release/compact_grammar_source.py archives)"
  while read -r crate checksum; do
    download_verified "https://static.crates.io/crates/${crate%-*}/${crate}.crate" \
      "${checksum}" "${grammar_archives}/${crate}.crate"
  done <<<"${grammar_archive_pins}"
  grammar_prepare_args=()
  [[ -z "${notify_source}" ]] || grammar_prepare_args=(--notify-source "${notify_source}")
  compact_grammar_source="$(python3 -B scripts/release/compact_grammar_source.py prepare \
    --archives "${grammar_archives}" --lock-file Cargo.lock \
    --output "${stage_dir}/compact-grammars" "${grammar_prepare_args[@]}")"
  install -m 0644 "${compact_grammar_source}/provenance.json" \
    "${artifact_stage}/ctx-compact-grammar-provenance.json"
fi
cargo_lock_sha256="$(sha256_file Cargo.lock)"
version="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; d=json.load(sys.stdin); print(next(p["version"] for p in d["packages"] if p["name"]=="ctx"))')"

windows_launcher_artifact=""
windows_launcher_sha256=""
if [[ "${needs_windows}" == "1" ]]; then
  eval "$(python3 scripts/public-cli-release-targets.py shell windows-x64)"
  launcher_triple="${CTX_PUBLIC_TARGET_TRIPLE}"
  launcher_target_dir="${work_dir}/linux-release-factory/windows-x64-launcher"
  launcher_cargo_home="${CARGO_HOME:-${HOME}/.cargo}"
  [[ "${launcher_cargo_home}" == /* ]] || launcher_cargo_home="${repo_root}/${launcher_cargo_home}"
  launcher_encoded_flags="$(python3 -c 'import os; print(os.environ.get("CARGO_ENCODED_RUSTFLAGS", "\x1f".join(os.environ.get("RUSTFLAGS", "").split())), end="")')"
  for remap in "${repo_root}=/ctx/src" "${work_dir}=/ctx/build" "${launcher_cargo_home}=/ctx/cargo"; do
    launcher_encoded_flags+="${launcher_encoded_flags:+$'\x1f'}--remap-path-prefix=${remap}"
  done
  launcher_build_env=(
    "LZMA_API_STATIC=1"
    "CARGO_TARGET_DIR=${launcher_target_dir}"
    "CARGO_ENCODED_RUSTFLAGS=${launcher_encoded_flags}"
    "CTX_RELEASE_BUILD_SOURCE_COMMIT=${source_commit}"
    "CTX_RELEASE_BUILD_CARGO_LOCK_SHA256=${cargo_lock_sha256}"
    "CTX_RELEASE_BUILD_TARGET=${launcher_triple}"
  )
  env "${launcher_build_env[@]}" \
    "${cargo_zigbuild_bin}" zigbuild --manifest-path "${repo_root}/Cargo.toml" \
      -p ctx-task-launcher --release --locked --target "${launcher_triple}" -j "${cargo_jobs}"
  launcher_source="${launcher_target_dir}/${launcher_triple}/release/ctx-task-launcher.exe"
  llvm-strip --strip-all "${launcher_source}"
  windows_launcher_artifact="${stage_dir}/ctx-task-launcher.exe"
  install -m 0755 "${launcher_source}" "${windows_launcher_artifact}"
  if [[ "${official}" == "1" ]]; then
    scripts/run-windows-release-signing.sh launcher \
      "${windows_launcher_artifact}" "${stage_dir}/launcher-signing"
  fi
  windows_launcher_sha256="$(sha256_file "${windows_launcher_artifact}")"
fi

build_target() {
  local target_id="$1" platform triple build_triple binary raw target_dir
  local encoded_flags remap cargo_home="${CARGO_HOME:-${HOME}/.cargo}"
  local CTX_PUBLIC_TARGET_PLATFORM CTX_PUBLIC_TARGET_TRIPLE CTX_PUBLIC_TARGET_BINARY
  local CTX_PUBLIC_TARGET_GLIBC_MAX
  local -a build_env notify_args=()
  eval "$(python3 "${repo_root}/scripts/public-cli-release-targets.py" shell "${target_id}")"
  platform="${CTX_PUBLIC_TARGET_PLATFORM}"
  triple="${CTX_PUBLIC_TARGET_TRIPLE}"
  build_triple="${triple}"
  if [[ "${target_id}" == linux-* ]]; then
    [[ "${CTX_PUBLIC_TARGET_GLIBC_MAX}" =~ ^[0-9]+\.[0-9]+$ ]] || \
      die "Linux target ${target_id} has no valid GLIBC ceiling"
    build_triple="${triple}.${CTX_PUBLIC_TARGET_GLIBC_MAX}"
  fi
  binary="${CTX_PUBLIC_TARGET_BINARY}"
  raw="ctx"
  [[ "${target_id}" != "windows-x64" ]] || raw="ctx.exe"
  target_dir="${work_dir}/linux-release-factory/${target_id}"
  [[ "${cargo_home}" == /* ]] || cargo_home="${repo_root}/${cargo_home}"
  # Cargo's encoded flags take precedence, including an explicitly empty value.
  encoded_flags="$(python3 -c 'import os; print(os.environ.get("CARGO_ENCODED_RUSTFLAGS", "\x1f".join(os.environ.get("RUSTFLAGS", "").split())), end="")')"
  # Rust source locations in panic messages survive release debug stripping.
  for remap in "${repo_root}=/ctx/src" "${work_dir}=/ctx/build" "${cargo_home}=/ctx/cargo"; do
    encoded_flags+="${encoded_flags:+$'\x1f'}--remap-path-prefix=${remap}"
  done
  if [[ "${target_id}" == macos-* ]]; then
    # Leave deterministic load-command space for the Developer ID signature.
    # Without this, the x86_64 Mach-O can place __text immediately after the
    # existing commands, leaving rcodesign nowhere to add LC_CODE_SIGNATURE.
    encoded_flags+=$'\x1f'"-Clink-arg=-Wl,-headerpad,0x1000"
    encoded_flags+=$'\x1f'"--remap-path-prefix=${notify_source}=/ctx/deps/notify-9.0.0-rc.4"
    notify_args=(--config "${stage_dir}/notify/config.toml")
  fi
  if [[ "${legacy_compatible:-0}" == "1" ]]; then
    encoded_flags+=$'\x1f'"--remap-path-prefix=${compact_grammar_source}=/ctx/deps"
    notify_args=(--config "${compact_grammar_source}/config.toml")
    if [[ "${target_id}" == macos-* ]]; then
      notify_args=(--config "${compact_grammar_source}/config-notify.toml")
    fi
  fi
  build_env=(
    # Build locked lzma sources; the host library can exceed the target ABI.
    "LZMA_API_STATIC=1"
    "CARGO_TARGET_DIR=${target_dir}"
    "CARGO_ENCODED_RUSTFLAGS=${encoded_flags}"
    "CTX_RELEASE_BUILD_SOURCE_COMMIT=${source_commit}"
    "CTX_RELEASE_BUILD_CARGO_LOCK_SHA256=${cargo_lock_sha256}"
    "CTX_RELEASE_BUILD_TARGET=${triple}"
  )
  if [[ "${legacy_compatible:-0}" == "1" ]]; then
    build_env+=("CARGO_PROFILE_RELEASE_OPT_LEVEL=s" "CARGO_PROFILE_RELEASE_LTO=thin"
      "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1")
  fi
  if [[ "${target_id}" == macos-* ]]; then
    build_env+=("SDKROOT=${macos_sdk_root}" "MACOSX_DEPLOYMENT_TARGET=13.0")
  fi
  if [[ "${target_id}" == "windows-x64" && -n "${windows_launcher_artifact:-}" ]]; then
    build_env+=("CTX_TASK_LAUNCHER=${windows_launcher_artifact}")
  fi
  env "${build_env[@]}" \
    "${cargo_zigbuild_bin}" zigbuild --manifest-path "${repo_root}/Cargo.toml" \
      "${cargo_feature_args[@]}" \
      "${notify_args[@]}" \
      -p ctx --bin ctx --release --locked --target "${build_triple}" -j "${cargo_jobs}"
  if [[ "${target_id}" == macos-* ]]; then
    # Cargo's release profile strips debug data, but the Linux cross-link can
    # retain Mach-O private nlist entries. Remove those before signing and
    # before the static artifact contract; keep the UUID for native symbols.
    llvm-strip -S -x "${target_dir}/${triple}/release/${raw}"
  fi
  install -m 0755 "${target_dir}/${triple}/release/${raw}" "${artifact_stage}/${binary}"
  if [[ "${target_id}" == "windows-x64" ]]; then
    python3 - "${artifact_stage}/${binary}" "${windows_launcher_artifact}" <<'PY'
import pathlib, sys
artifact = pathlib.Path(sys.argv[1]).read_bytes()
launcher = pathlib.Path(sys.argv[2]).read_bytes()
if launcher not in artifact:
    raise SystemExit("ctx.exe does not embed the exact signed task launcher bytes")
PY
  fi
  if [[ "${target_id}" == "linux-x64" ]]; then
    "${artifact_stage}/${binary}" --version >"${artifact_stage}/${binary}.version"
    grep -Fx "ctx ${version}" "${artifact_stage}/${binary}.version" >/dev/null
  else
    printf 'not run on this host: %s\n' "${platform}" >"${artifact_stage}/${binary}.version"
  fi
}
for target_id in "${target_ids[@]}"; do
  build_target "${target_id}" &
  pids+=("$!")
  if [[ "${#pids[@]}" -ge "${build_parallelism}" ]]; then
    wait "${pids[0]}"
    pids=("${pids[@]:1}")
  fi
done
for pid in "${pids[@]}"; do
  wait "${pid}"
done

if [[ "${official}" == "1" && "${needs_macos}" == "1" ]]; then
  export CTX_MACOS_RELEASE_SOURCE_COMMIT="${source_commit}"
  for target_id in "${target_ids[@]}"; do
    case "${target_id}" in
      macos-*)
        eval "$(python3 scripts/public-cli-release-targets.py shell "${target_id}")"
        scripts/run-macos-release-signing.sh "${target_id}" cli \
          "${artifact_stage}/${CTX_PUBLIC_TARGET_BINARY}" "${artifact_stage}"
        ;;
    esac
  done
fi

if [[ "${official}" == "1" && "${needs_windows}" == "1" ]]; then
  eval "$(python3 scripts/public-cli-release-targets.py shell windows-x64)"
  scripts/run-windows-release-signing.sh cli \
    "${artifact_stage}/${CTX_PUBLIC_TARGET_BINARY}" "${artifact_stage}"
fi

for target_id in "${target_ids[@]}"; do
  eval "$(python3 scripts/public-cli-release-targets.py shell "${target_id}")"
  platform="${CTX_PUBLIC_TARGET_PLATFORM}"
  binary="${CTX_PUBLIC_TARGET_BINARY}"
  artifact="${artifact_stage}/${binary}"
  if [[ "${legacy_compatible}" == "1" ]]; then
    [[ "$(stat -c '%s' "${artifact}")" -lt 134217728 ]] || \
      die "legacy-compatible ${target_id} artifact must be smaller than 128 MiB"
  fi
  sha256_file "${artifact}" >"${artifact}.sha256"
  llvm_args=()
  if [[ "${platform}" == "macos-x64" ]]; then
    # Linux is the construction authority for every target. The macOS x64
    # native validator/published-release checker may use its approved Darwin
    # snapshot, but this factory uses the fixed Linux package-root pair.
    llvm_args=(/usr/bin/llvm-readobj /usr/bin/llvm-objdump)
  fi
  CTX_PUBLIC_CLI_EXPECTED_VERSION="${version}" \
    scripts/check-public-cli-artifact.sh "${platform}" "${artifact_stage}" "${llvm_args[@]}"
  if [[ "${official}" == "1" || "${legacy_compatible}" == "1" ]]; then
    inventory="${stage_dir}/${target_id}.cargo-inventory.json"
    materials="${stage_dir}/${target_id}.cargo-materials.json"
    material_root="${stage_dir}/${target_id}.cargo-materials"
    notify_inventory_args=()
    if [[ "${target_id}" == macos-* ]]; then
      notify_inventory_args=(--notify-source "${notify_source}")
    fi
    if [[ "${legacy_compatible}" == "1" ]]; then
      notify_inventory_args+=(--compact-grammar-source "${compact_grammar_source}")
      inventory="${artifact}.cargo-inventory.json"
    fi
    python3 scripts/release/cargo-release-inventory.py \
      "${cargo_feature_args[@]}" \
      "${notify_inventory_args[@]}" \
      --repo "${repo_root}" --target "${CTX_PUBLIC_TARGET_TRIPLE}" \
      --target-output "${inventory}" --materials-output "${materials}" \
      --material-root "${material_root}"
  fi
  if [[ "${official}" == "1" ]]; then
    build_info_args=(
      --artifact "${artifact}" --cargo-lock Cargo.lock \
      --matrix contracts/release-targets-v1.json \
      --output "${artifact}.build-info.json" --platform "${platform}" \
      --recipe scripts/release/build-public-candidate-on-linux.sh \
      --rust-version "${rust_version}" --source-commit "${source_commit}" \
      --source-repo "${repo_root}" --static-status passed \
      --local-runtime-status not_run --local-runtime-authority not_run \
      --zig-version "${ZIG_VERSION}" \
      --cargo-zigbuild-version "${cargo_zigbuild_observed_version}" \
      --builder-authority "${builder_authority}" \
      --builder-os "${factory_host_os}" \
      --inspector-authority "${inspector_authority}" \
      --inspector-tool "${inspector_tool}"
    )
    if [[ "${target_id}" == "windows-x64" ]]; then
      build_info_args+=(--windows-task-launcher-sha256 "${windows_launcher_sha256}")
    fi
    if [[ "${target_id}" == macos-* ]]; then
      build_info_args+=(
        --macos-sdk-sha256 "${macos_sdk_sha256}"
        --macos-sdk-authority "${macos_sdk_authority}"
      )
    fi
    python3 scripts/release/linux-factory-build-info.py "${build_info_args[@]}"
    "${python_with_tomli[@]}" scripts/dependency-advisory-gate.py \
      --repo-root "${repo_root}" \
      --policy security/release-advisory-policy-v1.json \
      --exceptions security/release-advisory-exceptions-v1.json \
      --database-root "${CTX_OSV_DATABASE_DIR}" \
      --database-metadata "${CTX_OSV_DATABASE_METADATA}" \
      --scanner "${CTX_OSV_SCANNER}" --cargo-inventory "${inventory}" \
      --target-id "${target_id}" --output "${artifact}.dependency-advisory.json"
    "${python_with_tomli[@]}" scripts/release-sbom.py generate \
      --product core --version "${version}" --target-id "${target_id}" \
      --platform "${platform}" --artifact "${artifact}" \
      --build-info "${artifact}.build-info.json" --cargo-lock Cargo.lock \
      --module-file MODULE.bazel --module-lock MODULE.bazel.lock \
      --target-inventory "${inventory}" --license-materials "${materials}" \
      --runfiles-root "${material_root}" \
      --target-matrix contracts/release-targets-v1.json \
      --candidate-schema contracts/release-candidate-manifest-v1.schema.json \
      --workspace-manifest Cargo.toml \
      --index-manifest crates/ctx-history-index/Cargo.toml \
      --index-format-manifest crates/ctx-history-index-format/Cargo.toml \
      --index-query-manifest crates/ctx-history-index-query/Cargo.toml \
      --output "${artifact}.cdx.json" \
      --notices-output "${artifact}.third-party-notices.txt" \
      --size-report-output "${artifact}.size.json" \
      --candidate-manifest "${artifact}.candidate.json"
    sha256_file "${artifact}.cdx.json" >"${artifact}.cdx.json.sha256"
    sha256_file "${artifact}.third-party-notices.txt" >"${artifact}.third-party-notices.txt.sha256"
  fi
done

candidate_releasable=0
if [[ "${official}" == "1" && "${selection_complete}" == "1" ]]; then
  candidate_releasable=1
fi

python3 - "${artifact_stage}" "${source_commit}" "${official}" \
  "${selection_complete}" "${version}" "${target_ids[@]}" <<'PY'
import hashlib, json, os, sys
from pathlib import Path
root = Path(sys.argv[1])
commit = sys.argv[2]
official = sys.argv[3] == "1"
selection_complete = sys.argv[4] == "1"
version = sys.argv[5]
selected_targets = sys.argv[6:]
files=[]
for path in sorted(root.iterdir(), key=lambda item: item.name):
    if path.is_file() and not path.name.startswith("."):
        files.append({"file":path.name,"sha256":hashlib.sha256(path.read_bytes()).hexdigest(),"size_bytes":path.stat().st_size})
doc={
    "schema_version": 1,
    "kind": "ctx-linux-release-factory",
    "source_commit": commit,
    "version": version,
    "selected_targets": selected_targets,
    "releasable": official and selection_complete,
    "runtime_sidecars_included": False,
    "files": files,
}
(root/"ctx-release-factory.json").write_text(json.dumps(doc,sort_keys=True,separators=(",",":"))+"\n")
PY
if [[ "${candidate_releasable}" == "1" ]]; then
  python3 -I scripts/release/seal-linux-factory-candidate.py \
    --candidate-dir "${artifact_stage}" \
    --source-commit "${source_commit}" >/dev/null
fi
mv "${artifact_stage}" "${output_dir}"
trap - EXIT
rm -rf "${stage_dir}" "${sdk_cleanup:-}"
factory_status="non-promotable"
if [[ "${official}" != "1" ]]; then
  factory_status="diagnostic-unsigned"
elif [[ "${candidate_releasable}" == "1" ]]; then
  factory_status="releasable"
fi
printf 'Linux release factory complete: %s (%s)\n' \
  "${output_dir}" "${factory_status}"
