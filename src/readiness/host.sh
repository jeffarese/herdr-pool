# Run on the candidate. Never echo a path, status response, or error.
export LC_ALL=C
case ${hp_login:-} in
  *__HERDR_POOL_PATH__*__) p=${hp_login##*__HERDR_POOL_PATH__}; PATH=${p%__} ;;
  '') ;;
  *) exit 1 ;;
esac
hp_path=$PATH
export PATH="$PATH:/usr/sbin:/sbin"

os=$(uname -s)
arch=$(uname -m)
case $os in
  Darwin)
    cpus=$(sysctl -n hw.ncpu)
    load=$(sysctl -n vm.loadavg | awk '{print $2}')
    free=$(sysctl -n kern.memorystatus_level)
    bytes=$(sysctl -n hw.memsize)
    model=$(sysctl -n machdep.cpu.brand_string) ;;
  Linux)
    cpus=$(nproc || getconf _NPROCESSORS_ONLN)
    load=$(cut -d' ' -f1 /proc/loadavg)
    memory=$(awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2}
        END{if(t>0 && a!="") printf "%d %.0f",a*100/t,t*1024}' /proc/meminfo)
    free=${memory%% *}
    bytes=${memory#* }
    model=$(awk -F': *' '/^model name/{print $2; exit}' /proc/cpuinfo)
    if grep -qi microsoft /proc/sys/kernel/osrelease; then os=WSL; fi ;;
  *) os=unknown; cpus=; load=; free=; bytes=; model= ;;
esac
printf '%s %s\n' "$os" "${arch:--}"
printf '%s %s %s %s %s\n' "${cpus:--}" "${load:--}" "${free:--}" "${bytes:-0}" "$model"
PATH=$hp_path

# hc starts executable files directly. A shell's "command -v" can instead
# return a builtin such as true, even when /usr/bin/true is available.
# Do not look up relative paths in the core's working directory.
find_program() {
  case "$1" in
    /*) found=$1; [ -f "$found" ] && [ -x "$found" ]; return ;;
    ''|-*|*/*) return 1 ;;
  esac
  search=$PATH:
  while [ -n "$search" ]; do
    dir=${search%%:*}
    search=${search#*:}
    case $dir in /*) found=$dir/$1 ;; *) continue ;; esac
    if [ -f "$found" ] && [ -x "$found" ]; then return 0; fi
  done
  return 1
}

while [ "$#" -ge 2 ]; do
  mode=$1
  program=$2
  shift 2
  if ! find_program "$program"; then
    echo missing
  elif [ "$mode" = tool ] && [ "$program" = python3 ]; then
    if hp_agent_runtime; then echo installed; else echo missing; fi
  elif [ "$mode" = tool ]; then
    echo installed
  else
    case ${program##*/} in
      codex) codex_status "$found" ;;
      claude) claude_status "$found" ;;
      *) echo unverified ;;
    esac
  fi
done
