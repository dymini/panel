#!/bin/sh
# Refuse a patch release that is not a security release.
#
#   check-kind.sh 0.35.1             entries under "## [0.35.1]" in CHANGELOG.md
#   check-kind.sh 0.35.1 other.md    read another file
#
# Panels offer x.y.Z (Z > 0) as a security update and may install it without
# asking, so it must not add or remove features. Prints the kind of release.
set -eu

version="${1:?usage: check-kind.sh <version> [file]}"
version="${version#v}"
file="${2:-CHANGELOG.md}"

core="${version%%[-+]*}"
if [ "${core##*.}" = 0 ]; then
  echo feature
  exit 0
fi
section=$(sh "$(dirname "$0")/changelog.sh" "$version" "$file")
if printf '%s\n' "$section" | grep -Eq '^### (Added|Removed)[[:space:]]*$'; then
  echo "$version is a security update but its changelog has Added or Removed entries; release it as a new minor version" >&2
  exit 1
fi
echo security
