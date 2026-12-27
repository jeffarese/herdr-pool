# Find the interpreter in the login PATH. Apple's command-line tools
# launcher can open a graphical installer, even for an isolated -c probe.
hp_find_python() {
  case $(uname -s 2>/dev/null) in
    MINGW*|MSYS*)
      hp_python="$HOME/.local/share/herdr-pool/python/python.exe"
      if [ ! -x "$hp_python" ]; then
        hp_python=$(command -v python3 2>/dev/null) || return 1
        case "$hp_python" in */WindowsApps/*) return 1 ;; esac
      fi ;;
    *) hp_python=$(command -v python3 2>/dev/null) || return 1 ;;
  esac
  case $hp_python in /*) ;; *) return 1 ;; esac
  if [ "$hp_python" = /usr/bin/python3 ] || [ "$hp_python" -ef /usr/bin/python3 ]; then
    hp_system=$(uname -s 2>/dev/null) || return 1
    if [ "$hp_system" = Darwin ]; then
      xcode-select -p >/dev/null 2>&1 || return 1
    fi
  fi
  [ -f "$hp_python" ] && [ -x "$hp_python" ]
}
