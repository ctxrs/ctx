#!/usr/bin/env bash
set -euo pipefail

if [[ "${CTX_WINDOWS_TASK_TESTS_REQUIRED:-0}" != "1" ]]; then
  base_branch="${BUILDKITE_PULL_REQUEST_BASE_BRANCH:-}"
  changed_files=()
  if [[ -n "${base_branch}" ]] && git rev-parse --verify "origin/${base_branch}" >/dev/null 2>&1; then
    mapfile -t changed_files < <(git diff --name-only "origin/${base_branch}...${BUILDKITE_COMMIT:-HEAD}")
  elif git rev-parse --verify HEAD^ >/dev/null 2>&1; then
    mapfile -t changed_files < <(git diff --name-only HEAD^ HEAD)
  else
    mapfile -t changed_files < <(git diff-tree --no-commit-id --name-only -r HEAD)
  fi
  relevant=0
  for path in "${changed_files[@]}"; do
    case "${path}" in
      Cargo.lock|Cargo.toml|MODULE.bazel.lock|.buildkite/pipeline.yml|\
      crates/ctx-task-launcher/*|crates/ctx-daemon-runtime/*|crates/ctx-daemon-application/*|\
      scripts/release/*|scripts/run-windows-release-signing.sh|scripts/check-public-cli-*|\
      scripts/verify-windows-authenticode.ps1|scripts/buildkite/run-windows-task-tests.sh)
        relevant=1
        break
        ;;
    esac
  done
  if (( relevant == 0 )); then
    printf 'Windows task tests skipped: no relevant files changed\n'
    exit 0
  fi
fi

printf 'Running native Windows task-launcher and supervisor tests\n'
cargo nextest run -p ctx-task-launcher -p ctx-daemon-runtime -p ctx-daemon-application --no-fail-fast
