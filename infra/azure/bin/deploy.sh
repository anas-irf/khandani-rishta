#!/usr/bin/env bash
# Activates an uploaded API release on this VM, and rolls back if it doesn't become ready.
#
# Usage: deploy.sh <release-id>
# The release must already be unpacked in /opt/khandani/releases/<release-id>/.
set -euo pipefail

release_id="${1:?usage: deploy.sh <release-id>}"
root=/opt/khandani
release="${root}/releases/${release_id}"
ready_url="${READY_URL:-http://127.0.0.1:8080/readyz}"
# Seconds a release gets to answer /readyz. Start-up connects, migrates and loads reference data,
# which takes longer when the burstable VM is low on CPU credits.
ready_timeout="${READY_TIMEOUT:-90}"
keep_releases=5

if [[ ! -x "${release}/khandani-api" ]]; then
  echo "No executable at ${release}/khandani-api" >&2
  exit 1
fi

previous="$(readlink -e "${root}/current" || true)"

# Installs the release's systemd units, points `current` at it and restarts the API. The units
# travel with each release, so a rollback also puts back the units its release came with. The
# backup timer is enabled by hand on the production VM only (see infra/azure/README.md).
activate() {
  sudo install -m 0644 "$1"/systemd/* /etc/systemd/system/
  sudo systemctl daemon-reload
  sudo systemctl enable khandani-api >/dev/null 2>&1
  ln -sfn "$1" "${root}/current.next"
  mv -Tf "${root}/current.next" "${root}/current"
  # The folder's time now records the activation, which is what pruning sorts by.
  touch "$1"
  sudo systemctl restart khandani-api
}

wait_until_ready() {
  local deadline=$((SECONDS + ready_timeout))
  while ((SECONDS < deadline)); do
    if curl -fsS --max-time 2 "${ready_url}" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 1
}

activate "${release}"

if wait_until_ready; then
  echo "Release ${release_id} is live"
  # Keep the most recently activated releases for quick manual rollbacks, never the live one.
  live="$(readlink -e "${root}/current")"
  find "${root}/releases" -mindepth 1 -maxdepth 1 -type d -printf '%T@ %p\n' \
    | sort -rn \
    | tail -n +"$((keep_releases + 1))" \
    | cut -d' ' -f2- \
    | { grep -vxF "${live}" || true; } \
    | xargs -r rm -rf --
  exit 0
fi

echo "Release ${release_id} failed its readiness check" >&2
sudo journalctl -u khandani-api -n 50 --no-pager >&2 || true

if [[ -z "${previous}" || "${previous}" == "${release}" ]]; then
  echo "There is no other release to roll back to: the API is down" >&2
  exit 1
fi

# The previous release starts even if this one already migrated, because the API accepts
# migrations it doesn't know (docs/ci-cd.md, "Database migrations").
echo "Rolling back to $(basename "${previous}")" >&2
activate "${previous}"
if wait_until_ready; then
  echo "Rolled back: $(basename "${previous}") is live again" >&2
else
  echo "Rollback failed: $(basename "${previous}") is not ready either, so the API is down" >&2
  sudo journalctl -u khandani-api -n 50 --no-pager >&2 || true
fi
exit 1
