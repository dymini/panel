---
created_at: "2027-01-02T02:30:29.118026752+00:00"
doc: docs/decisions/0038-security-update-track.md
id: 0038-security-update-track
notes: "Security updates are patch releases of the installed minor version; feature updates are newer minor versions. The version is inside the signed manifest, so the kind cannot be forged, older releases need no new metadata, and installed panels keep working. Rejected: a separate kind field in release.json (older releases lack it) and trusting release notes (unsigned). Consequence: a patch release must not add or remove features, and fixes for main with unreleased features are cut from a release branch."
status: accepted
title: Patch releases are the security update track
type: decision
updated_at: "2027-01-02T02:30:29.118027731+00:00"
verify: null
---

# Patch releases are the security update track
