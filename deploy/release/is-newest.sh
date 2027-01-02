#!/bin/sh
# Succeed when a version is the newest stable one among the tags on stdin.
#
#   git tag | is-newest.sh v0.36.0
#
# A security release for an older version (v0.35.2 after v0.36.0) must not take
# over "latest" for the installers, image tags and docs. Pre-releases never do.
set -eu

version="${1:?usage: is-newest.sh <version>}"
version="${version#v}"
case "$version" in *-*) exit 1 ;; esac

newest=$( (sed 's/^v//'; echo "$version") | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
[ "$newest" = "$version" ]
