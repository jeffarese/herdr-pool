# Status commands run only on the candidate, without a terminal or input.
# Never use a version as proof or let a command print directly to hc.
codex_status() {
  reply=$("$1" login status </dev/null 2>&1)
  case "$?:$reply" in
    *[Ee]xpired*) echo expired ;;
    *:'Not logged in'*) echo signed_out ;;
    0:'Logged in using ChatGPT'|0:'Logged in using an API key'|0:'Logged in using an API key - '*) echo signed_in ;;
    *) echo unverified ;;
  esac
}

claude_status() {
  reply=$("$1" auth status --json </dev/null)
  code=$?
  case "$code:$reply" in
    1:[Ss]ession\ expired*|1:[Tt]oken\ expired*) echo expired; return ;;
  esac
  # Use an isolated JSON parser when available. Only a top-level boolean
  # counts. In particular neither an e-mail nor the string "true" is a login.
  if command -v python3 >/dev/null; then
    flag=$(printf '%s' "$reply" | python3 -I -S -c '
import json, sys
data = json.load(sys.stdin)
value = data.get("loggedIn")
if data.get("expired") is True or "expired" in str(data.get("error", "")).lower():
    print("expired")
elif value is True and not data.get("error"):
    print("yes")
elif value is False:
    print("no")
') || flag=
  else
    # Without Python accept only the CLI's flat status object with the
    # known leading field. Fail closed on ambiguous or truncated data.
    case "$code:$reply" in
      1:*[Ee]xpired*) echo expired; return ;;
      *'}') ;;
      *) echo unverified; return ;;
    esac
    flag=$(printf '%s\n' "$reply" | awk 'BEGIN{RS=","}
      {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "")
        if (closed) bad=1
        closed=sub(/[[:space:]]*[}]$/, "")
      }
      NR==1 {
        if ($0 ~ /^[{][[:space:]]*"loggedIn"[[:space:]]*:[[:space:]]*true$/) status="yes"
        if ($0 ~ /^[{][[:space:]]*"loggedIn"[[:space:]]*:[[:space:]]*false$/) status="no"
        next
      }
      /^"expired"[[:space:]]*:[[:space:]]*true$/ { status="expired"; next }
      /^"(loggedIn|error)"/ { bad=1 }
      !/^"[a-zA-Z0-9_]+"[[:space:]]*:[[:space:]]*("[^"\\]*"|true|false|null)$/ { bad=1 }
      END { if (closed && !bad) print status }')
  fi
  case "$code:$flag" in
    0:yes) echo signed_in ;;
    *:no) echo signed_out ;;
    *:expired) echo expired ;;
    *) echo unverified ;;
  esac
}
