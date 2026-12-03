#!/usr/bin/env bash
# Tests infra/azure/bin/deploy.sh: activation, rollback, the report of a failed rollback and
# release pruning. sudo, systemctl, journalctl, curl and sleep are stubbed, and the script runs
# against a temporary folder instead of /opt/khandani. Needs GNU coreutils and findutils (Linux).
#
# Usage: infra/azure/tests/deploy-test.sh [path/to/deploy.sh]
# The conditions passed to check are evaluated later on purpose, and read rc and out there.
# shellcheck disable=SC2016,SC2034
set -u

under_test="${1:-$(dirname "$0")/../bin/deploy.sh}"
passed=0
failed=0

check() { # description, condition
  if eval "$2"; then
    passed=$((passed + 1))
    echo "  ok: $1"
  else
    failed=$((failed + 1))
    echo "  FAIL: $1"
  fi
}

setup() {
  W="$(mktemp -d)"
  export ROOT="$W/opt"
  export LOG="$W/log"
  mkdir -p "$ROOT/releases" "$W/bin"
  : >"$LOG"
  cat >"$W/bin/sudo" <<'EOF'
#!/usr/bin/env bash
echo "sudo $*" >> "$LOG"
if [[ "$1" == "systemctl" && "$2" == "restart" ]]; then
  echo "restart -> $(basename "$(readlink -e "$ROOT/current")")" >> "$LOG"
fi
exit 0
EOF
  # Ready only while `current` points at a release named in READY_RELEASES.
  cat >"$W/bin/curl" <<'EOF'
#!/usr/bin/env bash
cur="$(basename "$(readlink -e "$ROOT/current")")"
for r in $READY_RELEASES; do [[ "$r" == "$cur" ]] && exit 0; done
exit 7
EOF
  printf '#!/usr/bin/env bash\nexit 0\n' >"$W/bin/sleep"
  chmod +x "$W/bin/"*
  sed 's#^root=/opt/khandani$#root="${ROOT}"#' "$under_test" >"$W/deploy.sh"
  if ! grep -q '^root="${ROOT}"$' "$W/deploy.sh"; then
    echo "deploy.sh no longer sets root=/opt/khandani on its own line; update this test" >&2
    exit 2
  fi
}

release() { # id, age in days (the archive's ./ entry gives the folder its build time)
  mkdir -p "$ROOT/releases/$1/systemd" "$ROOT/releases/$1/bin"
  printf '#!/bin/sh\n' >"$ROOT/releases/$1/khandani-api"
  chmod +x "$ROOT/releases/$1/khandani-api"
  echo "unit of $1" >"$ROOT/releases/$1/systemd/khandani-api.service"
  touch -d "$2 days ago" "$ROOT/releases/$1"
}

deploy() { # release id; sets rc and out
  out="$(PATH="$W/bin:$PATH" READY_TIMEOUT=1 bash "$W/deploy.sh" "$1" 2>&1)"
  rc=$?
}

current() { basename "$(readlink -e "$ROOT/current")"; }

echo "A ready release goes live"
setup
release r1 3
release r2 1
ln -s "$ROOT/releases/r1" "$ROOT/current"
READY_RELEASES="r1 r2" deploy r2
check "exits 0" '[[ $rc -eq 0 ]]'
check "current is r2" '[[ $(current) == r2 ]]'
check "installs the units of r2" 'grep -q "install -m 0644 $ROOT/releases/r2/systemd/" "$LOG"'
check "says it is live" '[[ $out == *"Release r2 is live"* ]]'

echo "A release that never gets ready rolls back to the previous one"
setup
release r1 3
release r2 1
ln -s "$ROOT/releases/r1" "$ROOT/current"
READY_RELEASES="r1" deploy r2
check "exits 1" '[[ $rc -eq 1 ]]'
check "current is r1 again" '[[ $(current) == r1 ]]'
check "restarts r2, then r1" '[[ $(grep "^restart" "$LOG" | tr "\n" " ") == "restart -> r2 restart -> r1 " ]]'
check "puts back the units of r1" '[[ $(grep -o "releases/r[12]/systemd" "$LOG" | tr "\n" " ") == "releases/r2/systemd releases/r1/systemd " ]]'
check "says the rollback is live" '[[ $out == *"Rolled back: r1 is live again"* ]]'

echo "A rollback that does not get ready either is reported"
setup
release r1 3
release r2 1
ln -s "$ROOT/releases/r1" "$ROOT/current"
READY_RELEASES="" deploy r2
check "exits 1" '[[ $rc -eq 1 ]]'
check "says the API is down" '[[ $out == *"Rollback failed: r1 is not ready either"* ]]'

echo "A first release that never gets ready has nothing to roll back to"
setup
release r1 1
READY_RELEASES="" deploy r1
check "exits 1" '[[ $rc -eq 1 ]]'
check "says so" '[[ $out == *"no other release to roll back to"* ]]'

echo "Redeploying an old release keeps it while it is live"
setup
for i in 1 2 3 4 5 6 7; do release "n$i" "$((10 - i))"; done
release old 30
ln -s "$ROOT/releases/n7" "$ROOT/current"
READY_RELEASES="old n7" deploy old
check "exits 0" '[[ $rc -eq 0 ]]'
check "current is old" '[[ $(current) == old ]]'
check "old is still there" '[[ -x $ROOT/releases/old/khandani-api ]]'
check "keeps five releases" '[[ $(find "$ROOT/releases" -mindepth 1 -maxdepth 1 -type d | wc -l) -eq 5 ]]'
check "keeps the previous one" '[[ -d $ROOT/releases/n7 ]]'
check "prunes the oldest" '[[ ! -d $ROOT/releases/n1 ]]'

echo "A release without its binary changes nothing"
setup
release r1 3
mkdir -p "$ROOT/releases/broken"
ln -s "$ROOT/releases/r1" "$ROOT/current"
READY_RELEASES="r1" deploy broken
check "exits 1" '[[ $rc -eq 1 ]]'
check "current is still r1" '[[ $(current) == r1 ]]'
check "restarts nothing" '! grep -q "^restart" "$LOG"'

echo
echo "${passed} passed, ${failed} failed"
[[ ${failed} -eq 0 ]]
