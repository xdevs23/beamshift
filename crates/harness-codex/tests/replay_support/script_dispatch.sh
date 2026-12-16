#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
exec /bin/sh "$(dirname "$0")/$(basename "$0").body" "$@"
