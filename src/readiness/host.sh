# Bound host-wide /proc readings by the active cgroup v2 limits. Walk
# parents too, as a leaf may be unlimited inside a capped container.
hp_limits() {
  hp_base=$1
  hp_dir=$2
  while [ -d "$hp_dir" ]; do
    if [ -r "$hp_dir/cpu.max" ]; then
      read -r quota period < "$hp_dir/cpu.max"
      if [ "$quota" != max ] && [ "$period" -gt 0 ] && [ "$quota" -gt 0 ]; then
        n=$((quota / period))
        [ "$n" -gt 0 ] || n=1
        if [ "$n" -lt "$cpus" ]; then cpus=$n; fi
      fi
    fi
    if [ -r "$hp_dir/memory.max" ]; then
      read -r cap < "$hp_dir/memory.max"
      if [ "$cap" != max ] && [ "$cap" -gt 0 ]; then
        if [ "$cap" -lt "$bytes" ]; then bytes=$cap; fi
        if read -r used < "$hp_dir/memory.current"; then
          left=$((cap - used))
          [ "$left" -ge 0 ] || left=0
          if [ "$left" -lt "$available" ]; then available=$left; fi
        else
          available=0
        fi
      fi
    fi
    [ "$hp_dir" != "$hp_base" ] || break
    hp_dir=${hp_dir%/*}
  done
  if [ "$bytes" -gt 0 ]; then free=$((100 * available / bytes)); fi
}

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
  MINGW*|MSYS*)
    os=Windows
    hp_metrics=$(herdr-pool.exe __win-host </dev/null) || exit 1
    ;;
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
        END{if(t>0 && a!="") printf "%.0f %.0f",a*1024,t*1024}' /proc/meminfo)
    available=${memory%% *}
    bytes=${memory#* }
    free=
    cg=/sys/fs/cgroup
    group=$(sed -n 's/^0:://p' /proc/self/cgroup)
    case "$group" in
      /*/../*|/../*|*/..|/) group= ;;
    esac
    [ -d "$cg$group" ] || group=
    if [ -n "$memory" ]; then hp_limits "$cg" "$cg$group"; fi
    model=$(awk -F': *' '/^model name/{print $2; exit}' /proc/cpuinfo)
    if grep -qi microsoft /proc/sys/kernel/osrelease; then os=WSL; fi ;;
  *) os=unknown; cpus=; load=; free=; bytes=; model= ;;
esac
printf '%s %s\n' "$os" "${arch:--}"
if [ "$os" = Windows ]; then
  printf '%s\n' "$hp_metrics"
else
  printf '%s %s %s %s %s\n' "${cpus:--}" "${load:--}" "${free:--}" "${bytes:-0}" "$model"
fi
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
  hp_executable=$program
  case ${program##*/} in agp-codex) hp_executable=${program%-codex} ;; esac
  if ! find_program "$hp_executable"; then
    echo missing
  elif [ "$mode" = tool ] && [ "$program" = python3 ]; then
    if hp_agent_runtime; then echo installed; else echo missing; fi
  elif [ "$mode" = tool ]; then
    echo installed
  else
    case ${program##*/} in
      agp) agp_status "$found" claude ;;
      agp-codex) agp_status "$found" codex ;;
      codex) codex_status "$found" ;;
      claude) claude_status "$found" ;;
      *) echo unverified ;;
    esac
  fi
done
