#!/bin/sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
python3 "$here/lock_invariants.py"
"$here/fetch_guards.sh"
