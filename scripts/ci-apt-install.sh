#!/usr/bin/env bash
# Install packages in CI, moving to the next Ubuntu mirror when one is slow.
# Usage (as root): bash scripts/ci-apt-install.sh [apt-get install options] <package>...
#
# configure-ci-apt.sh only checks that a mirror answers. On 2026-12-01
# archive.ubuntu.com answered but took 8+ minutes for 220 MB (4 s the night
# before), which ran the Ubuntu desktop jobs out of time twice. Each attempt
# gets a few minutes; a slow mirror is skipped and the next one tried.
set -uo pipefail
apt_opts=(-o Acquire::Retries=2 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30)
. /etc/os-release
attempts=1; [ "$ID" = ubuntu ] && attempts=3
skip=
for attempt in $(seq 1 "$attempts"); do
  CI_APT_SKIP="$skip" bash "$(dirname "$0")/configure-ci-apt.sh" || exit 1
  host=$(cat /tmp/ci-apt-host 2>/dev/null || echo "")
  # Only the downloads are timed: a cut-off install could leave dpkg half done.
  if timeout 4m apt-get "${apt_opts[@]}" -o APT::Update::Error-Mode=any update \
     && DEBIAN_FRONTEND=noninteractive timeout 5m apt-get "${apt_opts[@]}" install -y --download-only "$@"; then
    DEBIAN_FRONTEND=noninteractive apt-get "${apt_opts[@]}" install -y "$@"
    exit $?
  fi
  echo "apt attempt $attempt failed or was too slow${host:+ on $host}" >&2
  [ -n "$host" ] || break
  skip="$skip $host"
done
exit 1
