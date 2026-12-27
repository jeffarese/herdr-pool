# Exercise the imports and OS features used by the supervisor and result
# reader. A program named python3 that only exits zero is not a runtime.
hp_agent_runtime() {
  hp_find_python || return 1
  hp_runtime=$(/usr/bin/env -i HOME="$HOME" PATH="$PATH" "$hp_python" -I -S -c '
import json, os, shutil, signal, stat, subprocess, sys, tempfile, time
from os import O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK, killpg
from os.path import commonpath, samestat
from subprocess import DEVNULL, Popen, TimeoutExpired, run
if (sys.version_info.major == 3 and sys.flags.isolated and sys.flags.no_site
    and os.open in os.supports_dir_fd and os.utime in os.supports_follow_symlinks
    and hasattr(os.stat_result, "st_mtime_ns")
    and hasattr(shutil, "which") and hasattr(time, "monotonic")):
    print("ready")
' </dev/null) && [ "$hp_runtime" = ready ]
}
